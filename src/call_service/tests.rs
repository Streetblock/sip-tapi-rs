use super::*;

fn controller() -> Controller<'static> {
    Controller {
        calls: BTreeMap::new(),
        transition: None,
        reply: None,
        events: broadcast::channel(16).0,
        notify: &|_| {},
        dial_host: "example.invalid".to_owned(),
        limit: MAX_CALLS,
    }
}

fn add(controller: &mut Controller<'_>, id: u32, state: State) -> Job {
    let job = controller.insert(
        id,
        "123".into(),
        Start::Dial("sip:123@example.invalid".into()),
    );
    controller.state(id, state);
    job
}

fn request(c: &mut Controller<'_>, cmd: LocalCommand) -> Result<Option<Job>> {
    let mut local = FIRST_LOCAL_ID;
    c.request(cmd, &mut local)
}

#[test]
fn failed_hold_never_grants_microphone_to_the_waiting_call() -> Result<()> {
    let mut c = controller();
    let mut a = add(&mut c, 1, State::Connected);
    let mut b = add(&mut c, 2, State::Offering);
    request(&mut c, LocalCommand::Answer)?;
    assert!(matches!(a.actions.try_recv()?, Action::SetHeld(true)));
    assert!(request(&mut c, LocalCommand::Dtmf("1".into())).is_err());
    assert!(request(&mut c, LocalCommand::Answer).is_err());
    c.update(1, Update::HoldResult(true, Err(anyhow!("488"))));
    assert!(b.actions.try_recv().is_err());
    assert_eq!(c.connected(), Some(1));
    assert_eq!(c.calls[&2].event.state, State::Offering);
    assert!(c.transition.is_none());
    Ok(())
}

#[test]
fn failed_swap_restores_previous_focus_without_reconnecting_either_call() -> Result<()> {
    let mut c = controller();
    let mut a = add(&mut c, 1, State::Connected);
    let mut b = add(&mut c, 2, State::Held);
    assert!(request(&mut c, LocalCommand::Resume).is_err());
    request(&mut c, LocalCommand::Swap)?;
    assert!(matches!(a.actions.try_recv()?, Action::SetHeld(true)));
    assert!(b.actions.try_recv().is_err());
    c.update(1, Update::HoldResult(true, Ok(())));
    assert_eq!(c.connected(), None);
    assert!(matches!(b.actions.try_recv()?, Action::SetHeld(false)));
    c.update(2, Update::HoldResult(false, Err(anyhow!("488"))));
    assert!(matches!(a.actions.try_recv()?, Action::SetHeld(false)));
    c.update(1, Update::HoldResult(false, Ok(())));
    assert_eq!(c.connected(), Some(1));
    assert_eq!(c.calls[&2].event.state, State::Held);
    Ok(())
}

#[test]
fn caller_cancels_during_automatic_hold() -> Result<()> {
    let mut c = controller();
    let mut a = add(&mut c, 1, State::Connected);
    let _b = add(&mut c, 2, State::Offering);
    request(&mut c, LocalCommand::Answer)?;
    assert!(matches!(a.actions.try_recv()?, Action::SetHeld(true)));
    c.update(2, Update::Ended(Ok(())));
    c.update(1, Update::HoldResult(true, Ok(())));
    assert!(matches!(a.actions.try_recv()?, Action::SetHeld(false)));
    c.update(1, Update::HoldResult(false, Ok(())));
    assert_eq!(c.connected(), Some(1));
    assert!(!c.full());
    Ok(())
}

#[test]
fn cancelled_consultation_releases_its_reservation_exactly_once() -> Result<()> {
    let mut c = controller();
    let mut a = add(&mut c, 1, State::Connected);
    let mut events = c.events.subscribe();
    assert!(request(&mut c, LocalCommand::Dial("200".into()))?.is_none());
    assert!(c.full());
    assert!(matches!(a.actions.try_recv()?, Action::SetHeld(true)));
    request(&mut c, LocalCommand::Hangup)?;
    assert!(!c.full());
    assert_eq!(events.try_recv()?.state, State::Disconnected);
    assert!(events.try_recv().is_err());
    assert!(c.update(1, Update::HoldResult(true, Ok(()))).is_none());
    assert!(matches!(a.actions.try_recv()?, Action::SetHeld(false)));
    c.update(1, Update::HoldResult(false, Ok(())));
    assert_eq!(c.connected(), Some(1));
    Ok(())
}

#[test]
fn ambiguous_offers_require_a_target_and_duplicate_ids_cannot_overwrite_calls() -> Result<()> {
    let mut c = controller();
    let a = add(&mut c, 1, State::Offering);
    let mut b = add(&mut c, 2, State::Offering);
    let mut events = c.events.subscribe();
    assert!(request(&mut c, LocalCommand::Answer).is_err());
    assert!(request(&mut c, LocalCommand::Hangup).is_err());
    assert!(
        request(
            &mut c,
            LocalCommand::Addressed(Command::Dial {
                id: 1,
                number: "123".into()
            })
        )
        .is_err()
    );
    assert!(events.try_recv().is_err());
    request(&mut c, LocalCommand::Addressed(Command::Answer { id: 2 }))?;
    assert!(matches!(b.actions.try_recv()?, Action::Answer));
    assert!(!a.stop.is_cancelled());
    Ok(())
}

fn tracked(c: &mut Controller<'_>, cmd: Command) -> oneshot::Receiver<bool> {
    let (reply, result) = oneshot::channel();
    let mut local = FIRST_LOCAL_ID;
    let _ = c.dispatch(LocalCommand::Addressed(cmd), Some(reply), &mut local);
    result
}

#[test]
fn answer_and_swap_report_failures_to_the_correct_request() -> Result<()> {
    let mut c = controller();
    let mut a = add(&mut c, 1, State::Connected);
    let mut b = add(&mut c, 2, State::Offering);
    let mut answer = tracked(&mut c, Command::Answer { id: 2 });
    assert!(matches!(a.actions.try_recv()?, Action::SetHeld(true)));
    assert!(!tracked(&mut c, Command::Hold { id: 1 }).try_recv()?);
    assert!(answer.try_recv().is_err());
    c.update(1, Update::HoldResult(true, Err(anyhow!("rejected"))));
    assert!(!answer.try_recv()?);
    assert_eq!(c.connected(), Some(1));
    assert!(b.actions.try_recv().is_err());

    let mut retry = tracked(&mut c, Command::Answer { id: 2 });
    assert!(matches!(a.actions.try_recv()?, Action::SetHeld(true)));
    c.update(1, Update::HoldResult(true, Ok(())));
    assert!(matches!(b.actions.try_recv()?, Action::Answer));
    assert!(retry.try_recv().is_err());
    c.update(2, Update::Connected);
    assert!(retry.try_recv()?);
    let mut swap = tracked(&mut c, Command::Swap { id: 1 });
    c.update(2, Update::HoldResult(true, Ok(())));
    assert!(swap.try_recv().is_err());
    c.update(1, Update::HoldResult(false, Err(anyhow!("resume failed"))));
    assert!(!swap.try_recv()?);
    assert!(matches!(b.actions.try_recv()?, Action::SetHeld(true)));
    assert!(matches!(b.actions.try_recv()?, Action::SetHeld(false)));
    c.update(2, Update::HoldResult(false, Ok(())));
    assert_eq!(c.connected(), Some(2));
    Ok(())
}

#[test]
fn blind_transfer_only_ends_the_original_on_confirmed_success() -> Result<()> {
    let mut c = controller();
    let mut a = add(&mut c, 1, State::Connected);
    let b = add(&mut c, 2, State::Held);
    let transfer = |number: &str| Command::BlindTransfer {
        id: 1,
        number: number.into(),
    };
    assert!(!tracked(&mut c, transfer("123?Replaces=untrusted")).try_recv()?);
    assert!(a.actions.try_recv().is_err());
    for confirmed in [false, true] {
        let mut reply = tracked(&mut c, transfer("+49321"));
        assert!(
            matches!(a.actions.try_recv()?, Action::Transfer(uri) if uri == "sip:+49321@example.invalid")
        );
        assert!(reply.try_recv().is_err());
        assert!(!a.stop.is_cancelled() && !b.stop.is_cancelled());
        let result = if confirmed {
            Ok(())
        } else {
            Err(anyhow!("REFER rejected"))
        };
        c.update(1, Update::TransferResult(result));
        assert_eq!(reply.try_recv()?, confirmed);
        assert_eq!(a.stop.is_cancelled(), confirmed);
        assert!(!b.stop.is_cancelled());
    }
    Ok(())
}

#[test]
fn attended_transfer_survives_consultation_bye_and_rejection() -> Result<()> {
    let mut c = controller();
    let mut original = add(&mut c, 1, State::Held);
    let mut consultation = add(&mut c, 2, State::Connected);
    let cmd = Command::CompleteTransfer {
        id: 1,
        consultation: 2,
    };
    for confirmed in [false, true] {
        let mut reply = tracked(&mut c, cmd.clone());
        assert!(matches!(
            consultation.actions.try_recv()?,
            Action::TransferTarget
        ));
        assert!(original.actions.try_recv().is_err());
        let uri = "sip:other@example.invalid?Replaces=encoded";
        c.update(2, Update::TransferTarget(Ok(uri.into())));
        assert!(matches!(original.actions.try_recv()?, Action::Transfer(value) if value == uri));
        if confirmed {
            c.update(2, Update::Ended(Ok(())));
            assert!(reply.try_recv().is_err());
            c.update(1, Update::TransferResult(Ok(())));
            assert!(reply.try_recv()?);
            assert!(original.stop.is_cancelled());
        } else {
            c.update(1, Update::TransferResult(Err(anyhow!("busy"))));
            assert!(!reply.try_recv()?);
            assert!(!original.stop.is_cancelled() && !consultation.stop.is_cancelled());
            assert_eq!(c.connected(), Some(2));
            assert_eq!(c.calls[&1].event.state, State::Held);
        }
    }
    Ok(())
}

#[test]
fn attended_transfer_cannot_use_an_ended_consultation() -> Result<()> {
    let mut c = controller();
    let mut a = add(&mut c, 1, State::Held);
    let b = add(&mut c, 2, State::Connected);
    let mut reply = tracked(
        &mut c,
        Command::CompleteTransfer {
            id: 1,
            consultation: 2,
        },
    );
    b.stop.cancel();
    c.update(
        2,
        Update::TransferTarget(Ok("sip:other@example.invalid".into())),
    );
    assert!(!reply.try_recv()?);
    assert!(a.actions.try_recv().is_err());
    assert!(!a.stop.is_cancelled());
    Ok(())
}

#[test]
fn failed_dial_after_explicit_hold_waits_for_one_provider_resume() -> Result<()> {
    let mut c = controller();
    let mut original = add(&mut c, 1, State::Connected);
    let mut hold = tracked(&mut c, Command::Hold { id: 1 });
    assert!(matches!(
        original.actions.try_recv()?,
        Action::SetHeld(true)
    ));
    c.update(1, Update::HoldResult(true, Ok(())));
    assert!(hold.try_recv()?);
    let b = request(
        &mut c,
        LocalCommand::Addressed(Command::Dial {
            id: 2,
            number: "555".into(),
        }),
    )?
    .context("missing consultation")?;
    c.update(b.id, Update::Ended(Err(anyhow!("486 Busy Here"))));
    assert!(c.transition.is_none());
    assert_eq!(c.calls[&1].event.state, State::Held);
    assert!(original.actions.try_recv().is_err());

    let mut resume = tracked(&mut c, Command::Resume { id: 1 });
    assert!(matches!(
        original.actions.try_recv()?,
        Action::SetHeld(false)
    ));
    assert!(!tracked(&mut c, Command::Resume { id: 1 }).try_recv()?);
    c.update(1, Update::HoldResult(false, Ok(())));
    assert!(resume.try_recv()?);
    assert_eq!(c.connected(), Some(1));
    assert!(original.actions.try_recv().is_err());
    Ok(())
}

#[test]
fn successful_attended_transfer_releases_both_live_dialogs() -> Result<()> {
    let mut c = controller();
    let original = add(&mut c, 1, State::Connected);
    let consultation = add(&mut c, 2, State::Held);
    let mut reply = tracked(
        &mut c,
        Command::CompleteTransfer {
            id: 1,
            consultation: 2,
        },
    );
    c.update(
        2,
        Update::TransferTarget(Ok("sip:other@example.invalid".into())),
    );
    assert!(!original.stop.is_cancelled() && !consultation.stop.is_cancelled());
    c.update(1, Update::TransferResult(Ok(())));
    assert!(reply.try_recv()?);
    assert!(original.stop.is_cancelled() && consultation.stop.is_cancelled());
    Ok(())
}

#[test]
fn reconnect_snapshot_reserves_dial_id_before_automatic_hold_finishes() -> Result<()> {
    let mut c = controller();
    let _a = add(&mut c, 1, State::Connected);
    let dial = LocalCommand::Addressed(Command::Dial {
        id: 2,
        number: "456".into(),
    });
    assert!(request(&mut c, dial)?.is_none());
    let reserved = Event {
        id: 2,
        state: State::Dialing,
        number: "456".into(),
    };
    assert_eq!(
        c.snapshot(),
        vec![c.calls[&1].event.clone(), reserved.clone()]
    );
    assert!(
        request(
            &mut c,
            LocalCommand::Addressed(Command::Dial {
                id: 2,
                number: "789".into()
            })
        )
        .is_err()
    );
    let _b = c
        .update(1, Update::HoldResult(true, Ok(())))
        .context("missing reserved dial")?;
    assert_eq!(c.snapshot(), vec![c.calls[&1].event.clone(), reserved]);
    c.update(2, Update::Ended(Err(anyhow!("rejected"))));
    assert_eq!(c.snapshot(), vec![c.calls[&1].event.clone()]);
    Ok(())
}

#[test]
fn bye_while_preparing_transfer_retrieves_the_remaining_held_call() -> Result<()> {
    for ended in [1, 2] {
        let mut c = controller();
        let other = 3 - ended;
        let mut held = add(&mut c, other, State::Held);
        let _active = add(&mut c, ended, State::Connected);
        let mut reply = tracked(
            &mut c,
            Command::CompleteTransfer {
                id: 1,
                consultation: 2,
            },
        );
        c.update(ended, Update::Ended(Ok(())));
        assert!(!reply.try_recv()?);
        if other == 2 {
            assert!(matches!(held.actions.try_recv()?, Action::TransferTarget));
        }
        assert!(matches!(held.actions.try_recv()?, Action::SetHeld(false)));
        c.update(
            2,
            Update::TransferTarget(Ok("sip:stale@example.invalid".into())),
        );
        c.update(other, Update::HoldResult(false, Ok(())));
        assert_eq!(c.connected(), Some(other));
        assert!(held.actions.try_recv().is_err());
    }
    Ok(())
}
