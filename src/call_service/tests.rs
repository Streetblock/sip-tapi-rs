use super::*;

fn controller() -> Controller<'static> {
    Controller {
        calls: BTreeMap::new(),
        transition: None,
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
