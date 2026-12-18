//! Transport and framing for the optional Windows TAPI provider.

use tokio::sync::{broadcast, mpsc};

#[cfg(any(windows, test))]
use crate::call_service::INCOMING_ID;
pub use crate::call_service::{Command, Event, State, valid_number};

#[cfg(any(windows, test))]
fn decode(line: &str) -> Option<Command> {
    let mut parts = line.split('\t');
    let verb = parts.next()?;
    let id: u32 = parts.next()?.parse().ok()?;
    if id == 0 {
        return None;
    }
    let command = match verb {
        "DIAL" if id < INCOMING_ID => {
            let number = parts.next().filter(|value| valid_number(value))?;
            Command::Dial {
                id,
                number: number.to_owned(),
            }
        }
        "ANSWER" if id >= INCOMING_ID => Command::Answer { id },
        "DROP" => Command::Drop { id },
        "HOLD" => Command::Hold { id },
        "RESUME" => Command::Resume { id },
        "SWAP" => Command::Swap { id },
        _ => return None,
    };
    parts.next().is_none().then_some(command)
}

#[cfg(any(windows, test))]
fn encode(event: &Event) -> String {
    let state = match event.state {
        State::Dialing => "DIALING",
        State::Ringback => "RINGBACK",
        State::Offering => "OFFERING",
        State::Connected => "CONNECTED",
        State::Held => "HELD",
        State::Disconnected => "DISCONNECTED",
    };
    let number = if valid_number(&event.number) {
        &event.number
    } else {
        ""
    };
    format!("EVENT\t{}\t{state}\t{number}\n", event.id)
}

pub fn spawn(
    commands: mpsc::Sender<Command>,
    events: broadcast::Sender<Event>,
) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        let server = sip_tapi_winpipe::create()?;
        tokio::spawn(windows::serve(server, commands, events.subscribe()));
    }
    #[cfg(not(windows))]
    let _ = (commands, events);
    Ok(())
}

#[cfg(windows)]
mod windows {
    use std::{collections::BTreeMap, io, time::Duration};

    use futures_util::StreamExt;
    use tokio::{
        io::{self as async_io, AsyncWrite, AsyncWriteExt},
        net::windows::named_pipe::NamedPipeServer,
    };
    use tokio_util::codec::{FramedRead, LinesCodec};

    use super::*;

    fn remember(active: &mut BTreeMap<u32, Event>, event: &Event) {
        if event.state == State::Disconnected {
            active.remove(&event.id);
        } else {
            active.insert(event.id, event.clone());
        }
    }

    async fn notify(writer: &mut (impl AsyncWrite + Unpin), event: &Event) -> io::Result<()> {
        let frame = encode(event);
        tokio::time::timeout(Duration::from_secs(2), writer.write_all(frame.as_bytes())).await?
    }

    async fn connected(
        pipe: &mut NamedPipeServer,
        commands: &mpsc::Sender<Command>,
        events: &mut broadcast::Receiver<Event>,
        active: &mut BTreeMap<u32, Event>,
    ) -> anyhow::Result<()> {
        let (reader, mut writer) = async_io::split(pipe);
        let mut lines = FramedRead::new(reader, LinesCodec::new_with_max_length(255));
        for event in active.values() {
            notify(&mut writer, event).await?;
        }
        loop {
            tokio::select! {
                line = lines.next() => {
                    let Some(line) = line else { return Ok(()) };
                    let command = decode(&line?).ok_or_else(|| anyhow::anyhow!("invalid TAPI command"))?;
                    commands.try_send(command)?;
                }
                event = events.recv() => {
                    let event = event?;
                    remember(active, &event);
                    notify(&mut writer, &event).await?;
                }
            }
        }
    }

    pub(super) async fn serve(
        mut pipe: NamedPipeServer,
        commands: mpsc::Sender<Command>,
        mut events: broadcast::Receiver<Event>,
    ) {
        let mut active = BTreeMap::new();
        loop {
            tokio::select! {
                result = pipe.connect() => {
                    if let Err(error) = result {
                        log::warn!("TAPI pipe unavailable: {error}");
                        return;
                    }
                    if let Err(error) = connected(&mut pipe, &commands, &mut events, &mut active).await {
                        if error.downcast_ref::<broadcast::error::RecvError>().is_some() {
                            active.clear();
                        }
                        log::debug!("TAPI client disconnected: {error}");
                    }
                    if let Err(error) = pipe.disconnect() {
                        log::warn!("TAPI pipe disconnected: {error}");
                        return;
                    }
                }
                result = events.recv() => match result {
                    Ok(event) => remember(&mut active, &event),
                    Err(broadcast::error::RecvError::Lagged(_)) => active.clear(),
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_ids_and_field_counts_are_checked() {
        assert_eq!(
            decode("DIAL\t8\t+4912345"),
            Some(Command::Dial {
                id: 8,
                number: "+4912345".into()
            })
        );
        assert_eq!(
            decode("ANSWER\t2147483648"),
            Some(Command::Answer { id: INCOMING_ID })
        );
        assert_eq!(decode("DROP\t2"), Some(Command::Drop { id: 2 }));
        assert_eq!(decode("HOLD\t8"), Some(Command::Hold { id: 8 }));
        assert_eq!(decode("RESUME\t8"), Some(Command::Resume { id: 8 }));
        assert_eq!(decode("SWAP\t8"), Some(Command::Swap { id: 8 }));
        assert_eq!(
            encode(&Event {
                id: 8,
                state: State::Held,
                number: "123".into(),
            }),
            "EVENT\t8\tHELD\t123\n"
        );
        for invalid in [
            "HOLD\t0",
            "RESUME\t1\t2",
            "SWAP\t",
            "DIAL\t0\t123",
            "DIAL\t2147483648\t123",
            "DIAL\t2\t**610",
            "DIAL\t2\t+123?x",
            "ANSWER\t8",
            "DROP\t2\t3",
        ] {
            assert_eq!(decode(invalid), None);
        }
    }

    #[test]
    fn caller_identity_cannot_add_another_frame() {
        let event = Event {
            id: INCOMING_ID,
            state: State::Offering,
            number: "alice\r\nEVENT".into(),
        };
        assert_eq!(encode(&event), "EVENT\t2147483648\tOFFERING\t\n");
    }
}
