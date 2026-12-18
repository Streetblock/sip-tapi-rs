use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Result, anyhow};
use tokio::sync::{broadcast, mpsc};
use tokio::time::Instant;

use super::{Action, Job, Notification, Start, Update};
use crate::config::Config;
use crate::media::Media;
use crate::sip::{Call, SipClient};

type Updates = mpsc::UnboundedSender<(u32, Update)>;
type Notify<'a> = &'a (dyn Fn(Notification) + Sync);

impl Job {
    pub(super) async fn run<F>(
        self,
        client: &SipClient,
        config: &Config,
        start_audio: &Mutex<impl FnMut(&mut Media) -> Result<F>>,
        notify: Notify<'_>,
        updates: &Updates,
    ) where
        F: Future<Output = Result<()>>,
    {
        let id = self.id;
        let result = self
            .serve(client, config, start_audio, notify, updates)
            .await;
        // Report the end only after the SIP permit and audio ports are released.
        let _ = updates.send((id, Update::Ended(result)));
    }

    async fn serve<F>(
        mut self,
        client: &SipClient,
        config: &Config,
        start_audio: &Mutex<impl FnMut(&mut Media) -> Result<F>>,
        notify: Notify<'_>,
        updates: &Updates,
    ) -> Result<()>
    where
        F: Future<Output = Result<()>>,
    {
        let id = self.id;
        if let Start::Offer(offer) = &mut self.start {
            let since = Instant::now();
            let reason = tokio::select! {
                biased;
                () = self.stop.cancelled() => Some("local hangup requested"),
                () = offer.ended() => {
                    notify(Notification::IncomingOfferEnded { id, elapsed: since.elapsed(), reason: offer.end_reason() });
                    return Ok(());
                }
                () = tokio::time::sleep(Duration::from_secs(45)) => Some("local ring timeout"),
                action = self.actions.recv() => match action {
                    Some(Action::Answer) => None,
                    _ => Some("offer cancelled"),
                },
            };
            if let Some(reason) = reason {
                notify(Notification::IncomingOfferEnded {
                    id,
                    elapsed: since.elapsed(),
                    reason: reason.into(),
                });
                let Start::Offer(offer) = self.start else {
                    unreachable!()
                };
                return offer.reject();
            }
        }

        let setup = async {
            let codecs = config.codec_preferences()?;
            match self.start {
                Start::Dial(destination) => {
                    let media = client.create_media(&config.ice_servers, codecs).await?;
                    client
                        .dial_with_ringback(&destination, media, || {
                            let _ = updates.send((id, Update::Ringback));
                        })
                        .await
                }
                Start::Offer(offer) => {
                    let media = offer.create_media(&config.ice_servers, codecs).await?;
                    offer.answer(media).await
                }
            }
        };
        let mut call = tokio::select! {
            biased;
            () = self.stop.cancelled() => return Ok(()),
            result = setup => result?,
        };
        if call.has_ended() {
            return Ok(());
        }
        let result = async {
            let mut digits = call.media.take_dtmf()?;
            call.media.attach_conference(id, self.conference.clone());
            // The lock protects only the synchronous factory call. Never
            // hold it over an await or require a Send headset stream.
            let driver = start_audio.lock().map_err(|_| anyhow!("audio factory unavailable"))?(&mut call.media)?;
            let mut driver = std::pin::pin!(driver);
            let _ = updates.send((id, Update::Connected));
            let mut signaling = std::pin::pin!(control(id, &mut call, &mut self.actions, notify, updates));
            loop {
                tokio::select! {
                    biased;
                    () = self.stop.cancelled() => return Ok(()),
                    () = &mut signaling => return Ok(()),
                    result = &mut driver => return result,
                    digit = digits.recv() => match digit {
                        Ok(digit) => notify(Notification::DtmfReceived { id, digit }),
                        Err(broadcast::error::RecvError::Lagged(count)) => notify(
                            Notification::ControlError(anyhow!("received DTMF queue lagged by {count} events"))
                        ),
                        Err(broadcast::error::RecvError::Closed) => return Ok(()),
                    }
                }
            }
        }.await;
        result.and(call.hangup().await)
    }
}

async fn control(
    id: u32,
    call: &mut Call,
    actions: &mut mpsc::Receiver<Action>,
    notify: Notify<'_>,
    updates: &Updates,
) {
    loop {
        tokio::select! {
            biased;
            () = call.ended() => return,
            action = actions.recv() => match action {
                Some(Action::SetHeld(held)) => {
                    let result = call.set_held(held).await;
                    if call.has_ended() { return; }
                    let _ = updates.send((id, Update::HoldResult(held, result)));
                }
                Some(Action::TransferTarget) => {
                    let _ = updates.send((id, Update::TransferTarget(call.transfer_target())));
                }
                Some(Action::Transfer(destination)) => {
                    let result = call.transfer(&destination).await;
                    let _ = updates.send((id, Update::TransferResult(result)));
                }
                Some(Action::Dtmf(digits)) => {
                    notify(match call.media.player().queue_dtmf(&digits) {
                        Ok(()) => Notification::DtmfQueued,
                        Err(err) => Notification::ControlError(err.context("DTMF")),
                    });
                }
                Some(Action::Answer) => {}
                None => return,
            }
        }
    }
}
