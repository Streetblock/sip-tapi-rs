//! Local three-way audio. One existing 20 ms sender drives the microphone
//! and the loudspeaker. Each dialog retains its own RTP clock and encoder.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context, Result, ensure};
use tokio::sync::{broadcast, watch};

use super::{MAX_FRAME_SAMPLES, MediaHold, PCM_RECEIVE_QUEUE};

// The device is separate from network hold. While the owner is remotely
// held the other leg must still be able to talk to the local user.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    Direct,
    Owner,
    Suppressed,
}

#[derive(Default, Clone)]
pub(crate) struct Conference(Arc<Mutex<Registry>>);

#[derive(Default)]
struct Registry {
    revision: u64,
    ports: BTreeMap<u32, Endpoint>,
    session: Option<Session>,
}

struct Endpoint {
    samples: usize,
    role: watch::Sender<Role>,
    hold: MediaHold,
}

struct Session {
    owner: u32,
    peer: u32,
    // None while SIP resume is outstanding. The peer has no device and
    // receives silence until the call controller commits both directions.
    mixer: Option<Mixer>,
}

impl Registry {
    fn session_for(&mut self, id: u32) -> Option<&mut Session> {
        self.session
            .as_mut()
            .filter(|s| s.owner == id || s.peer == id)
    }

    fn clear(&mut self) {
        if let Some(session) = self.session.take() {
            self.revision = self.revision.wrapping_add(1);
            for id in [session.owner, session.peer] {
                if let Some(port) = self.ports.get(&id) {
                    port.role.send_if_modified(|role| {
                        let changed = *role != Role::Direct;
                        *role = Role::Direct;
                        changed
                    });
                }
            }
        }
    }
}

impl Conference {
    fn lock(&self) -> MutexGuard<'_, Registry> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn prepare(&self, active: u32, held: u32) -> Result<()> {
        let mut registry = self.lock();
        ensure!(
            registry.session.is_none(),
            "Conference already in progress."
        );
        ensure!(active != held, "Conference requires two different dialogs.");
        ensure!(
            registry.ports.contains_key(&active) && registry.ports.contains_key(&held),
            "Conference requires a live PCM driver on both calls."
        );
        registry.ports[&held].role.send_replace(Role::Suppressed);
        registry.revision = registry.revision.wrapping_add(1);
        registry.session = Some(Session {
            owner: active,
            peer: held,
            mixer: None,
        });
        Ok(())
    }

    pub(crate) fn join(&self) -> Result<()> {
        let mut registry = self.lock();
        let Registry {
            ports,
            session,
            revision,
        } = &mut *registry;
        let session = session
            .as_mut()
            .context("Conference setup was cancelled.")?;
        ensure!(session.mixer.is_none(), "Conference already active.");
        let owner = ports
            .get(&session.owner)
            .context("Active PCM driver stopped.")?;
        let peer = ports
            .get(&session.peer)
            .context("Held PCM driver stopped.")?;
        *revision = revision.wrapping_add(1);
        session.mixer = Some(Mixer::new(owner, peer));
        owner.role.send_replace(Role::Owner);
        Ok(())
    }

    pub(crate) fn clear(&self) {
        self.lock().clear();
    }

    #[cfg(test)]
    pub(crate) fn test_ports(&self, active: u32, held: u32) -> impl Sized + use<> {
        [active, held].map(|id| {
            Attachment::new(id, self.clone())
                .open(8_000, super::HoldControl::new().subscribe())
                .unwrap()
        })
    }
}

/// Attached before invoking the application's audio factory. Register a
/// participant only if the factory actually takes the continuous PCM driver.
pub(super) struct Attachment {
    id: u32,
    conference: Conference,
    role: watch::Sender<Role>,
}

impl Attachment {
    pub(super) fn new(id: u32, conference: Conference) -> Self {
        Self {
            id,
            conference,
            role: watch::Sender::new(Role::Direct),
        }
    }

    pub(super) fn role(&self) -> watch::Receiver<Role> {
        self.role.subscribe()
    }

    pub(super) fn open(&self, rate: u32, hold: MediaHold) -> Result<Arc<Port>> {
        ensure!(
            matches!(rate, 8_000 | 16_000),
            "Unsupported conference PCM rate."
        );
        let mut registry = self.conference.lock();
        ensure!(
            !registry.ports.contains_key(&self.id),
            "PCM port already in use."
        );
        registry.ports.insert(
            self.id,
            Endpoint {
                samples: (rate / 50) as usize,
                role: self.role.clone(),
                hold,
            },
        );
        Ok(Arc::new(Port {
            id: self.id,
            conference: self.conference.clone(),
            speaker: broadcast::channel(PCM_RECEIVE_QUEUE).0,
        }))
    }
}

pub(super) struct Port {
    id: u32,
    conference: Conference,
    pub(super) speaker: broadcast::Sender<Arc<[i16]>>,
}

impl Drop for Port {
    fn drop(&mut self) {
        // A BYE or an audio-device failure can precede its controller event.
        // Cut a live bridge immediately. During setup, keep a resumed peer
        // muted if the owner disappears until the controller resolves the
        // failed join (re-hold, or resume privately after the owner's BYE).
        let mut registry = self.conference.lock();
        if registry
            .session
            .as_ref()
            .is_some_and(|s| s.peer == self.id || (s.owner == self.id && s.mixer.is_some()))
        {
            registry.clear();
        }
        registry.ports.remove(&self.id);
    }
}

impl Port {
    pub(super) fn revision(&self) -> u64 {
        self.conference.lock().revision
    }

    #[cfg(test)]
    fn receive(&self, samples: &[i16]) {
        self.receive_at(self.revision(), samples);
    }

    pub(super) fn receive_at(&self, revision: u64, samples: &[i16]) {
        let mut registry = self.conference.lock();
        if registry.revision != revision {
            return;
        }
        if let Some(session) = registry.session_for(self.id) {
            if let Some(mixer) = &mut session.mixer {
                mixer.receive(self.id == session.owner, samples);
                return;
            }
            if self.id == session.peer {
                return;
            }
        }
        if self.speaker.receiver_count() > 0 {
            let _ = self.speaker.send(Arc::from(samples));
        }
    }

    // Keep the device/hold check, nonblocking microphone dequeue and routing
    // in the same critical section. No samples captured before a private-to-
    // shared transition can cross the boundary even if it falls between ticks.
    pub(super) fn tick(
        &self,
        capture: impl FnOnce() -> [i16; MAX_FRAME_SAMPLES],
    ) -> [i16; MAX_FRAME_SAMPLES] {
        let mut registry = self.conference.lock();
        let Some(session) = registry.session_for(self.id) else {
            return capture();
        };
        let owner = self.id == session.owner;
        if let Some(mixer) = &mut session.mixer {
            return mixer.tick(owner, capture, &self.speaker);
        }
        let mut frame = capture();
        if !owner {
            frame.fill(0);
        }
        frame
    }
}

struct Source {
    hold: MediaHold,
    samples: usize,
    incoming: VecDeque<i16>,
}

impl Source {
    fn new(port: &Endpoint) -> Self {
        let mut hold = port.hold.clone();
        hold.is_held();
        Self {
            hold,
            samples: port.samples,
            incoming: VecDeque::new(),
        }
    }
}

struct Mixer {
    device: watch::Sender<Role>,
    owner: Source,
    peer: Source,
    to_peer: VecDeque<i16>,
}

impl Mixer {
    fn new(owner: &Endpoint, peer: &Endpoint) -> Self {
        Self {
            device: owner.role.clone(),
            owner: Source::new(owner),
            peer: Source::new(peer),
            to_peer: VecDeque::new(),
        }
    }

    fn refresh(&mut self) -> (bool, bool) {
        let (owner_held, a) = self.owner.hold.snapshot();
        let (peer_held, b) = self.peer.hold.snapshot();
        if a || b {
            // Neither participant should hear queued private speech on
            // resume, even if a hold started and ended between two ticks.
            self.owner.incoming.clear();
            self.peer.incoming.clear();
            self.to_peer.clear();
        }
        if b {
            // The mic is clocked by the owner. Its own hold subscription
            // cannot see a change on the peer, so invalidate capture too.
            self.device.send_replace(Role::Owner);
        }
        (owner_held, peer_held)
    }

    fn receive(&mut self, owner: bool, samples: &[i16]) {
        let (a_held, b_held) = self.refresh();
        let (source, held) = if owner {
            (&mut self.owner, a_held)
        } else {
            (&mut self.peer, b_held)
        };
        if !held {
            // Accept variable packet sizes up to a full 120 ms Opus packet.
            push_latest(&mut source.incoming, samples, 6 * source.samples);
        }
    }

    fn tick(
        &mut self,
        owner: bool,
        capture: impl FnOnce() -> [i16; MAX_FRAME_SAMPLES],
        speaker: &broadcast::Sender<Arc<[i16]>>,
    ) -> [i16; MAX_FRAME_SAMPLES] {
        let (a_held, b_held) = self.refresh();
        let mut frame = capture();
        if !owner {
            frame.fill(0);
            if !b_held {
                take_frame(&mut self.to_peer, &mut frame[..self.peer.samples]);
            }
            return frame;
        }

        let n = self.owner.samples;
        let m = self.peer.samples;
        let mut a = [0; MAX_FRAME_SAMPLES];
        let mut b = [0; MAX_FRAME_SAMPLES];
        let mut converted = [0; MAX_FRAME_SAMPLES];
        let mut speaker_frame = [0; MAX_FRAME_SAMPLES];
        take_frame(&mut self.owner.incoming, &mut a[..n]);
        take_frame(&mut self.peer.incoming, &mut b[..m]);
        convert(&b[..m], &mut converted[..n]);
        // A hears mic + B, B hears mic + A, and the headset hears A + B.
        // Saturate on overlap without attenuating a single speaker.
        for i in 0..n {
            let mic = frame[i];
            speaker_frame[i] = a[i].saturating_add(converted[i]);
            frame[i] = if a_held {
                0
            } else {
                mic.saturating_add(converted[i])
            };
            a[i] = mic.saturating_add(a[i]);
        }
        if !b_held {
            convert(&a[..n], &mut b[..m]);
            // The RTP clocks can drift. Bound the skew, dropping stale audio.
            push_latest(&mut self.to_peer, &b[..m], 3 * m);
        }
        if speaker.receiver_count() > 0 {
            let _ = speaker.send(Arc::from(&speaker_frame[..n]));
        }
        frame
    }
}

fn take_frame(queue: &mut VecDeque<i16>, frame: &mut [i16]) {
    for sample in frame {
        *sample = queue.pop_front().unwrap_or(0);
    }
}

fn push_latest(queue: &mut VecDeque<i16>, input: &[i16], capacity: usize) {
    let input = &input[input.len().saturating_sub(capacity)..];
    queue.drain(..(queue.len() + input.len()).saturating_sub(capacity));
    queue.extend(input);
}

// The two supported PCM rates have an exact 2:1 ratio. Convert complete
// clocked frames, independent of packet boundaries and RTP timestamp rates.
fn convert(input: &[i16], output: &mut [i16]) {
    let average = |a: i16, b: i16| ((i32::from(a) + i32::from(b)) / 2) as i16;
    match input.len().cmp(&output.len()) {
        std::cmp::Ordering::Equal => output.copy_from_slice(input),
        std::cmp::Ordering::Greater => {
            for (dst, pair) in output.iter_mut().zip(input.as_chunks::<2>().0) {
                *dst = average(pair[0], pair[1]);
            }
        }
        std::cmp::Ordering::Less => {
            for (i, dst) in output.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let current = input[i];
                let next = input.get(i + 1).copied().unwrap_or(current);
                dst.copy_from_slice(&[current, average(current, next)]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt;
    use tokio::sync::mpsc;

    use super::*;
    use crate::media::{HoldControl, PCM_INPUT_QUEUE, realtime_frames};

    struct Leg {
        port: Arc<Port>,
        hold: HoldControl,
        device: MediaHold,
    }

    fn leg(conference: &Conference, id: u32, rate: u32) -> Result<Leg> {
        let attachment = Attachment::new(id, conference.clone());
        let hold = HoldControl::new();
        Ok(Leg {
            port: attachment.open(rate, hold.subscribe())?,
            device: hold.subscribe().with_role(attachment.role()),
            hold,
        })
    }

    #[test]
    fn three_distinct_outputs_at_both_pcm_rates_and_no_self_audio() -> Result<()> {
        for (n, m) in [(160, 160), (320, 320), (160, 320), (320, 160)] {
            let conference = Conference::default();
            let a = leg(&conference, 1, n as u32 * 50)?;
            let b = leg(&conference, 2, m as u32 * 50)?;
            let mut headset = a.port.speaker.subscribe();
            let secondary = b.port.speaker.subscribe();
            conference.prepare(1, 2)?;
            // Until SIP has confirmed the resume, only A has a private path.
            b.port.receive(&vec![4_000; m]);
            a.port.receive(&vec![7_000; n]);
            assert_eq!(headset.try_recv()?.as_ref(), vec![7_000; n]);
            assert_eq!(
                b.port.tick(|| [500; MAX_FRAME_SAMPLES]),
                [0; MAX_FRAME_SAMPLES]
            );
            conference.join()?;
            assert!(conference.join().is_err());
            // Split one RTP frame into different packet lengths.
            a.port.receive(&vec![1_000; n / 4]);
            a.port.receive(&vec![1_000; 3 * n / 4]);
            b.port.receive(&vec![3_000; m]);
            let sent_a = a.port.tick(|| [7_000; MAX_FRAME_SAMPLES]);
            let sent_b = b.port.tick(|| [-23_000; MAX_FRAME_SAMPLES]);
            assert_eq!(&sent_a[..n], vec![10_000; n]);
            assert_eq!(&sent_b[..m], vec![8_000; m]);
            assert_eq!(headset.try_recv()?.as_ref(), vec![4_000; n]);
            assert!(secondary.is_empty());

            // Saturate on overlap rather than wrapping around at full scale.
            a.port.receive(&vec![30_000; n]);
            b.port.receive(&vec![30_000; m]);
            assert_eq!(
                &a.port.tick(|| [20_000; MAX_FRAME_SAMPLES])[..n],
                vec![i16::MAX; n]
            );
            assert_eq!(
                &b.port.tick(|| [0; MAX_FRAME_SAMPLES])[..m],
                vec![i16::MAX; m]
            );
            assert_eq!(headset.try_recv()?.as_ref(), vec![i16::MAX; n]);
        }
        Ok(())
    }

    #[tokio::test]
    async fn private_capture_and_receive_buffers_never_cross_join_hold_or_split() -> Result<()> {
        let conference = Conference::default();
        let a = leg(&conference, 1, 8_000)?;
        let b = leg(&conference, 2, 8_000)?;
        let (mic, pcm) = mpsc::channel(PCM_INPUT_QUEUE);
        let mut capture = realtime_frames(pcm, 160, a.device.clone(), Some(a.port.clone()));
        let peer = || b.port.tick(|| [0; MAX_FRAME_SAMPLES])[0];

        mic.send(vec![6_000; 480]).await?;
        assert_eq!(capture.next().await.unwrap()[0], 6_000);
        conference.prepare(1, 2)?;
        mic.send(vec![8_000; 160]).await?;
        conference.join()?;
        assert_eq!(capture.next().await.unwrap()[0], 0);
        assert_eq!(peer(), 0);
        mic.send(vec![1_000; 160]).await?;
        assert_eq!(capture.next().await.unwrap()[0], 1_000);
        assert_eq!(peer(), 1_000);

        b.hold.remote.send_replace(true);
        assert_eq!(capture.next().await.unwrap()[0], 0);
        mic.send(vec![9_000; 480]).await?;
        a.port.receive(&[5_000; 480]);
        assert_eq!(capture.next().await.unwrap()[0], 9_000);
        assert_eq!(peer(), 0);
        b.hold.remote.send_replace(false);
        assert_eq!(capture.next().await.unwrap()[0], 0);
        assert_eq!(peer(), 0);

        // A complete hold cycle before the next peer tick must invalidate
        // samples the owner's clock had already mixed and queued.
        mic.send(vec![4_000; 480]).await?;
        assert_eq!(capture.next().await.unwrap()[0], 4_000);
        b.hold.local.send_replace(true);
        b.hold.local.send_replace(false);
        assert_eq!(peer(), 0);
        assert_eq!(capture.next().await.unwrap()[0], 0);
        mic.send(vec![3_000; 480]).await?;
        assert_eq!(capture.next().await.unwrap()[0], 3_000);
        conference.clear();
        assert_eq!(capture.next().await.unwrap()[0], 0);
        assert_eq!(peer(), 0);
        Ok(())
    }

    #[test]
    fn remote_hold_on_the_device_owner_preserves_the_other_private_path() -> Result<()> {
        let conference = Conference::default();
        let mut a = leg(&conference, 1, 16_000)?;
        let mut b = leg(&conference, 2, 8_000)?;
        let mut headset = a.port.speaker.subscribe();
        conference.prepare(1, 2)?;
        conference.join()?;
        a.hold.remote.send_replace(true);
        assert!(!a.device.is_held() && b.device.is_held());
        a.port.receive(&[9_000; 320]);
        b.port.receive(&[3_000; 160]);
        assert_eq!(a.port.tick(|| [2_000; 320]), [0; 320]);
        assert_eq!(headset.try_recv()?.as_ref(), &[3_000; 320]);
        assert_eq!(&b.port.tick(|| [123; 320])[..160], &[2_000; 160]);
        drop(a);
        assert!(!b.device.is_held());
        assert_eq!(&b.port.tick(|| [4_000; 320])[..160], &[4_000; 160]);
        assert!(conference.prepare(1, 2).is_err());
        Ok(())
    }

    #[test]
    fn losing_the_owner_during_resume_keeps_the_peer_muted_until_rollback() -> Result<()> {
        let conference = Conference::default();
        let a = leg(&conference, 1, 8_000)?;
        let mut b = leg(&conference, 2, 8_000)?;
        let speaker = b.port.speaker.subscribe();
        conference.prepare(1, 2)?;
        drop(a);
        assert!(conference.join().is_err());
        assert!(b.device.is_held());
        b.port.receive(&[5_000; 160]);
        assert!(speaker.is_empty());
        assert_eq!(
            b.port.tick(|| [6_000; MAX_FRAME_SAMPLES]),
            [0; MAX_FRAME_SAMPLES]
        );
        b.hold.local.send_replace(true);
        conference.clear();
        assert!(b.device.is_held());
        b.hold.local.send_replace(false);
        assert!(!b.device.is_held());
        Ok(())
    }

    #[test]
    fn late_decoded_audio_cannot_cross_a_routing_change() -> Result<()> {
        let conference = Conference::default();
        let a = leg(&conference, 1, 8_000)?;
        let b = leg(&conference, 2, 8_000)?;
        let speaker = a.port.speaker.subscribe();
        conference.prepare(1, 2)?;
        let private = a.port.revision();
        conference.join()?;
        a.port.receive_at(private, &[5_000; 160]);
        let shared = a.port.revision();
        a.port.tick(|| [0; MAX_FRAME_SAMPLES]);
        assert_eq!(
            b.port.tick(|| [0; MAX_FRAME_SAMPLES]),
            [0; MAX_FRAME_SAMPLES]
        );
        assert_eq!(speaker.len(), 1);
        conference.clear();
        a.port.receive_at(shared, &[8_000; 160]);
        assert_eq!(speaker.len(), 1);
        Ok(())
    }

    #[test]
    fn clock_skew_discards_old_samples_and_underflow_adds_silence() -> Result<()> {
        let conference = Conference::default();
        let a = leg(&conference, 1, 8_000)?;
        let b = leg(&conference, 2, 8_000)?;
        conference.prepare(1, 2)?;
        conference.join()?;
        let silence = || [0; MAX_FRAME_SAMPLES];
        for i in 1..=15 {
            a.port.receive(&[i; 160]);
            b.port.receive(&[-i; 160]);
        }
        for i in 10..=15 {
            assert_eq!(&a.port.tick(silence)[..160], &[-i; 160]);
        }
        for i in 13..=15 {
            assert_eq!(&b.port.tick(silence)[..160], &[i; 160]);
        }
        assert_eq!(b.port.tick(silence), silence());
        assert_eq!(a.port.tick(silence), silence());
        Ok(())
    }
}
