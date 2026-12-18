//! Transport and framing for the optional Windows TAPI provider.

use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use crate::call_service::{CallService, LocalCommand};

pub use crate::call_service::{Command, Event, State, valid_number};
#[cfg(any(windows, test))]
use crate::call_service::{INCOMING_ID, Request};

#[cfg(any(windows, test))]
fn positive_id(value: &str) -> Option<u32> {
    if !value.bytes().all(|digit| digit.is_ascii_digit()) {
        return None;
    }
    value.parse().ok().filter(|id| *id != 0)
}

/// v3 adds local conferences. Control requests and results use a connection-local ID.
#[cfg(any(windows, test))]
fn envelope(line: &str) -> Option<(Option<u32>, &str)> {
    if let Some(fields) = line.strip_prefix("REQ\t") {
        let (id, command) = fields.split_once('\t')?;
        Some((Some(positive_id(id)?), command))
    } else {
        Some((None, line))
    }
}

#[cfg(any(windows, test))]
fn decode(line: &str) -> Option<Command> {
    let mut parts = line.split('\t');
    let verb = parts.next()?;
    let id = positive_id(parts.next()?)?;
    let command = match verb {
        // The last ID before the console range is reserved for the local
        // conference parent in Windows. Only real dialogs use this wire.
        "DIAL" if id < INCOMING_ID / 2 - 1 => {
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
        "CONFERENCE" => {
            let other = positive_id(parts.next()?)?;
            if other == id {
                return None;
            }
            Command::Conference { id, other }
        }
        "SPLIT" => Command::Split { id },
        "BLIND" => Command::BlindTransfer {
            id,
            number: parts
                .next()
                .filter(|number| valid_number(number))?
                .to_owned(),
        },
        "COMPLETE" => {
            let consultation = positive_id(parts.next()?)?;
            if consultation == id {
                return None;
            }
            Command::CompleteTransfer { id, consultation }
        }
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
        State::Conferenced => "CONFERENCED",
        State::Disconnected => "DISCONNECTED",
    };
    let number = if valid_number(&event.number) {
        &event.number
    } else {
        ""
    };
    format!("EVENT\t{}\t{state}\t{number}\n", event.id)
}

/// Connect a console service to the Windows provider. The guest path does
/// not open a pipe. On other platforms only the console sends commands.
pub fn spawn(
    local: mpsc::Receiver<LocalCommand>,
    events: broadcast::Sender<Event>,
    stop: CancellationToken,
) -> anyhow::Result<CallService> {
    let (commands, addressed) = mpsc::channel(16);
    #[cfg(windows)]
    {
        let server = sip_tapi_winpipe::create()?;
        tokio::spawn(windows::serve(server, commands));
    }
    #[cfg(not(windows))]
    drop(commands);
    Ok(CallService::with_adapter(addressed, local, events, stop))
}

#[cfg(any(windows, test))]
mod windows {
    use std::{collections::BTreeSet, io, time::Duration};

    use futures_util::{StreamExt, stream::FuturesUnordered};
    #[cfg(windows)]
    use tokio::net::windows::named_pipe::NamedPipeServer;
    use tokio::{
        io::{self as async_io, AsyncRead, AsyncWrite, AsyncWriteExt},
        sync::oneshot,
    };
    use tokio_util::codec::{FramedRead, LinesCodec};

    use super::*;

    async fn write(writer: &mut (impl AsyncWrite + Unpin), frame: &str) -> io::Result<()> {
        tokio::time::timeout(Duration::from_secs(2), writer.write_all(frame.as_bytes())).await?
    }

    async fn result(
        writer: &mut (impl AsyncWrite + Unpin),
        id: u32,
        success: bool,
    ) -> io::Result<()> {
        let status = if success { "OK" } else { "ERROR" };
        write(writer, &format!("RESULT\t{id}\t{status}\n")).await
    }

    pub(super) async fn connected(
        pipe: &mut (impl AsyncRead + AsyncWrite + Unpin),
        commands: &mpsc::Sender<Request>,
    ) -> anyhow::Result<()> {
        // Never reconstruct a live call list from a possibly lagged event
        // cache. The controller supplies an atomic snapshot and the stream
        // immediately following it for each provider connection.
        let (snapshot, ready) = oneshot::channel();
        commands.send(Request::Snapshot(snapshot)).await?;
        let (active, mut events) = ready.await?;
        let (reader, mut writer) = async_io::split(pipe);
        let mut lines = FramedRead::new(reader, LinesCodec::new_with_max_length(255));
        let mut results = FuturesUnordered::new();
        let mut pending = BTreeSet::new();
        for event in active {
            write(&mut writer, &encode(&event)).await?;
        }
        write(&mut writer, "READY\n").await?;
        loop {
            tokio::select! {
                // A successful call control operation publishes state before it
                // resolves its request. Preserve this order on the pipe.
                biased;
                event = events.recv() => {
                    // On lag, reconnect and replay an authoritative snapshot.
                    write(&mut writer, &encode(&event?)).await?;
                }
                Some((id, success)) = results.next(), if !results.is_empty() => {
                    pending.remove(&id);
                    result(&mut writer, id, success).await?;
                }
                line = lines.next() => {
                    let Some(line) = line else { return Ok(()) };
                    let line = line?;
                    let (id, body) = envelope(&line).ok_or_else(|| anyhow::anyhow!("invalid TAPI request"))?;
                    if let Some(id) = id {
                        anyhow::ensure!(!pending.contains(&id), "duplicate TAPI request ID");
                    }
                    let Some(command) = decode(body) else {
                        if let Some(id) = id {
                            result(&mut writer, id, false).await?;
                            continue;
                        }
                        anyhow::bail!("invalid TAPI command");
                    };
                    let reply = id.map(|id| {
                        pending.insert(id);
                        let (reply, done) = oneshot::channel();
                        results.push(async move { (id, done.await.unwrap_or(false)) });
                        reply
                    });
                    // Never block the pipe on SIP, including during a REFER.
                    // Dropping the reply on overload resolves only this request.
                    if let Err(error) = commands.try_send(Request::Control { command, reply })
                        && (id.is_none() || matches!(error, mpsc::error::TrySendError::Closed(_)))
                    {
                        anyhow::bail!("TAPI command channel unavailable");
                    }
                }
            }
        }
    }

    #[cfg(windows)]
    pub(super) async fn serve(mut pipe: NamedPipeServer, commands: mpsc::Sender<Request>) {
        loop {
            tokio::select! {
                () = commands.closed() => return,
                result = pipe.connect() => {
                    if let Err(error) = result {
                        log::warn!("TAPI pipe unavailable: {error}");
                        return;
                    }
                }
            }
            if let Err(error) = connected(&mut pipe, &commands).await {
                log::debug!("TAPI client disconnected: {error}");
            }
            if let Err(error) = pipe.disconnect() {
                log::warn!("TAPI pipe disconnected: {error}");
                return;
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
        assert_eq!(envelope("REQ\t99\tHOLD\t1"), Some((Some(99), "HOLD\t1")));
        assert_eq!(envelope("REQ\t0\tHOLD\t1"), None);
        assert_eq!(envelope("REQ\t+1\tHOLD\t1"), None);
        assert_eq!(
            decode("BLIND\t8\t+49123"),
            Some(Command::BlindTransfer {
                id: 8,
                number: "+49123".into()
            })
        );
        assert_eq!(
            decode("COMPLETE\t2147483648\t8"),
            Some(Command::CompleteTransfer {
                id: INCOMING_ID,
                consultation: 8
            })
        );
        assert_eq!(
            decode("CONFERENCE\t2147483648\t8"),
            Some(Command::Conference {
                id: INCOMING_ID,
                other: 8
            })
        );
        assert_eq!(decode("SPLIT\t8"), Some(Command::Split { id: 8 }));
        assert_eq!(
            encode(&Event {
                id: 8,
                state: State::Conferenced,
                number: "123".into()
            }),
            "EVENT\t8\tCONFERENCED\t123\n"
        );
        for invalid in [
            "CONFERENCE\t8",
            "CONFERENCE\t8\t8",
            "CONFERENCE\t8\t0",
            "CONFERENCE\t8\t9\t10",
            "SPLIT\t0",
            "SPLIT\t1\t2",
            "BLIND\t8\tsip:123@example.org",
            "BLIND\t8\t123?Replaces=extra",
            "BLIND\t8\t12",
            "COMPLETE\t1\t1",
            "COMPLETE\t8\t0",
            "COMPLETE\t1\t2\t3",
            "HOLD\t0",
            "RESUME\t1\t2",
            "SWAP\t",
            "DIAL\t0\t123",
            "DIAL\t1073741823\t123",
            "DIAL\t1073741824\t123",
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

    #[tokio::test]
    async fn pipe_reports_state_before_success_and_correlates_overlapping_results()
    -> anyhow::Result<()> {
        use std::time::Duration;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (mut server, client) = tokio::io::duplex(512);
        let (commands, mut requests) = mpsc::channel(4);
        let (events, receive) = broadcast::channel(4);
        let serve = windows::connected(&mut server, &commands);
        let drive = async {
            let (read, mut write) = tokio::io::split(client);
            let mut lines = BufReader::new(read).lines();
            let Request::Snapshot(snapshot) = requests.recv().await.unwrap() else {
                panic!("expected initial snapshot request")
            };
            let first = Event {
                id: 1,
                state: State::Connected,
                number: "123".into(),
            };
            let second = Event {
                id: 2,
                state: State::Held,
                number: "456".into(),
            };
            snapshot.send((vec![first, second], receive)).unwrap();
            assert_eq!(
                lines.next_line().await?.unwrap(),
                "EVENT\t1\tCONNECTED\t123"
            );
            assert_eq!(lines.next_line().await?.unwrap(), "EVENT\t2\tHELD\t456");
            assert_eq!(lines.next_line().await?.unwrap(), "READY");
            write
                .write_all(b"REQ\t7\tHOLD\t1\nREQ\t8\tRESUME\t2\n")
                .await?;
            let Request::Control {
                command: Command::Hold { id: 1 },
                reply: Some(first),
            } = requests.recv().await.unwrap()
            else {
                panic!("expected hold")
            };
            let Request::Control {
                command: Command::Resume { id: 2 },
                reply: Some(second),
            } = requests.recv().await.unwrap()
            else {
                panic!("expected resume")
            };
            second.send(false).unwrap();
            assert_eq!(lines.next_line().await?.unwrap(), "RESULT\t8\tERROR");
            events.send(Event {
                id: 1,
                state: State::Held,
                number: "123".into(),
            })?;
            first.send(true).unwrap();
            assert_eq!(lines.next_line().await?.unwrap(), "EVENT\t1\tHELD\t123");
            assert_eq!(lines.next_line().await?.unwrap(), "RESULT\t7\tOK");
            write
                .write_all(b"REQ\t9\tCOMPLETE\t1\t1\nDROP\t2\n")
                .await?;
            assert_eq!(lines.next_line().await?.unwrap(), "RESULT\t9\tERROR");
            assert!(matches!(
                requests.recv().await.unwrap(),
                Request::Control {
                    command: Command::Drop { id: 2 },
                    reply: None
                }
            ));
            write.shutdown().await?;
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::try_join!(serve, drive)
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn conference_replay_and_split_preserve_both_dialog_ids() -> anyhow::Result<()> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (mut server, client) = tokio::io::duplex(512);
        let (commands, mut requests) = mpsc::channel(4);
        let (events, receive) = broadcast::channel(4);
        let drive = async {
            let (read, mut write) = tokio::io::split(client);
            let mut lines = BufReader::new(read).lines();
            let Request::Snapshot(snapshot) = requests.recv().await.unwrap() else {
                panic!("expected initial snapshot")
            };
            let first = Event {
                id: 8,
                state: State::Conferenced,
                number: "123".into(),
            };
            let second = Event {
                id: INCOMING_ID,
                state: State::Conferenced,
                number: "456".into(),
            };
            snapshot
                .send((vec![first.clone(), second.clone()], receive))
                .unwrap();
            for frame in [
                "EVENT\t8\tCONFERENCED\t123",
                "EVENT\t2147483648\tCONFERENCED\t456",
                "READY",
            ] {
                assert_eq!(lines.next_line().await?.unwrap(), frame);
            }
            write.write_all(b"REQ\t10\tSPLIT\t2147483648\n").await?;
            let Request::Control {
                command: Command::Split { id: INCOMING_ID },
                reply: Some(split),
            } = requests.recv().await.unwrap()
            else {
                panic!("expected split")
            };
            events.send(Event {
                state: State::Held,
                ..second.clone()
            })?;
            events.send(Event {
                state: State::Connected,
                ..first.clone()
            })?;
            split.send(true).unwrap();
            for frame in [
                "EVENT\t2147483648\tHELD\t456",
                "EVENT\t8\tCONNECTED\t123",
                "RESULT\t10\tOK",
            ] {
                assert_eq!(lines.next_line().await?.unwrap(), frame);
            }
            write
                .write_all(b"REQ\t11\tCONFERENCE\t8\t2147483648\n")
                .await?;
            let Request::Control {
                command:
                    Command::Conference {
                        id: 8,
                        other: INCOMING_ID,
                    },
                reply: Some(join),
            } = requests.recv().await.unwrap()
            else {
                panic!("expected conference")
            };
            events.send(first)?;
            events.send(second)?;
            join.send(true).unwrap();
            for frame in [
                "EVENT\t8\tCONFERENCED\t123",
                "EVENT\t2147483648\tCONFERENCED\t456",
                "RESULT\t11\tOK",
            ] {
                assert_eq!(lines.next_line().await?.unwrap(), frame);
            }
            write.shutdown().await?;
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::try_join!(windows::connected(&mut server, &commands), drive)
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn a_lagged_pipe_reconnects_with_fresh_state_and_no_event_gap() -> anyhow::Result<()> {
        use std::time::Duration;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        tokio::time::timeout(Duration::from_secs(2), async {
            let (commands, mut requests) = mpsc::channel(4);
            let (events, _) = broadcast::channel(1);
            let held = Event {
                id: 8,
                state: State::Held,
                number: "123".into(),
            };
            let (mut server, client) = tokio::io::duplex(512);
            let setup = async {
                let Request::Snapshot(snapshot) = requests.recv().await.unwrap() else {
                    panic!("expected initial snapshot")
                };
                snapshot.send((Vec::new(), events.subscribe())).unwrap();
                // Force the one-element subscription to lag before polling it.
                events.send(Event {
                    state: State::Connected,
                    ..held.clone()
                })?;
                events.send(held.clone())?;
                assert_eq!(
                    BufReader::new(client).lines().next_line().await?.unwrap(),
                    "READY"
                );
                Ok::<_, anyhow::Error>(())
            };
            let (error, setup) = tokio::join!(windows::connected(&mut server, &commands), setup);
            setup?;
            assert!(matches!(
                error
                    .unwrap_err()
                    .downcast_ref::<broadcast::error::RecvError>(),
                Some(broadcast::error::RecvError::Lagged(_))
            ));

            let (mut server, client) = tokio::io::duplex(512);
            let reconnect = async {
                let Request::Snapshot(snapshot) = requests.recv().await.unwrap() else {
                    panic!("expected new snapshot after lag")
                };
                snapshot
                    .send((vec![held.clone()], events.subscribe()))
                    .unwrap();
                // A concurrent hangup belongs to the new stream, after replay.
                events.send(Event {
                    state: State::Disconnected,
                    ..held
                })?;
                let (read, mut write) = tokio::io::split(client);
                let mut lines = BufReader::new(read).lines();
                for expected in [
                    "EVENT\t8\tHELD\t123",
                    "READY",
                    "EVENT\t8\tDISCONNECTED\t123",
                ] {
                    assert_eq!(lines.next_line().await?.unwrap(), expected);
                }
                write.shutdown().await?;
                Ok::<_, anyhow::Error>(())
            };
            tokio::try_join!(windows::connected(&mut server, &commands), reconnect)?;
            Ok::<_, anyhow::Error>(())
        })
        .await?
    }
}
