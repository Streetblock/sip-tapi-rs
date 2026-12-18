//! In-dialog REFER. Register the implicit subscription before sending because
//! the first NOTIFY may arrive before the REFER response (RFC 3515 §2.4.4).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rsipstack::dialog::DialogId;
use rsipstack::dialog::dialog::TransactionHandle;
use rsipstack::dialog::invite_dialog::InviteDialog;
use rsipstack::sip::prelude::HeadersExt;
use rsipstack::sip::{Param, Request, StatusCode, Uri};
use rsipstack::transaction::key::TransactionRole;
use tokio::sync::oneshot;
use tokio::time::timeout;

use super::{SIP_TIMEOUT, parse_uri};

#[derive(Clone, Default)]
pub(super) struct Transfers(Arc<Mutex<Option<Subscription>>>);

struct Subscription {
    dialog: InviteDialog,
    first: bool,
    final_status: Option<oneshot::Sender<Notice>>,
}

struct Notice {
    id: Option<u32>,
    status: u16,
    terminated: bool,
}

impl Transfers {
    pub(super) async fn send(&self, dialog: &InviteDialog, destination: &str) -> Result<()> {
        ensure!(
            dialog.state().is_confirmed(),
            "REFER requires a confirmed call"
        );
        let uri = destination_uri(destination)?;
        let (sender, receiver) = oneshot::channel();
        {
            let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some(Subscription {
                dialog: dialog.clone(),
                first: slot.is_none(),
                final_status: Some(sender),
            });
        }
        let response = timeout(SIP_TIMEOUT, dialog.refer(uri, None, None))
            .await
            .context("REFER timed out")??
            .context("no REFER response")?;
        ensure!(
            (200..300).contains(&response.status_code.code()),
            "REFER rejected with {}",
            response.status_code
        );
        ensure!(
            response.status_code != StatusCode::NoNotification
                && !response.headers.iter().any(|header| {
                    header.name().eq_ignore_ascii_case("Refer-Sub")
                        && header.value().trim().eq_ignore_ascii_case("false")
                }),
            "REFER accepted without a result subscription"
        );
        let cseq = response.cseq_header()?.seq()?;
        let notice = timeout(Duration::from_secs(75), receiver)
            .await
            .context("no final NOTIFY for REFER")??;
        ensure!(
            notice.id.is_none_or(|id| id == cseq),
            "wrong REFER subscription"
        );
        ensure!(
            (200..300).contains(&notice.status),
            "transfer failed with SIP {}",
            notice.status
        );
        Ok(())
    }

    pub(super) async fn notify(&self, request: &Request, handle: TransactionHandle) {
        let result = Notice::parse(request).and_then(|notice| {
            self.match_subscription(&notice)
                .map(|sender| (sender, notice))
        });
        match result {
            Err(status) => {
                let _ = handle.reply(status).await;
            }
            Ok((sender, notice)) => {
                // Queue our 200 before the controller can tear down the call.
                if handle.reply(StatusCode::OK).await.is_ok()
                    && let Some(sender) = sender
                {
                    let _ = sender.send(notice);
                }
            }
        }
    }

    fn match_subscription(
        &self,
        notice: &Notice,
    ) -> Result<Option<oneshot::Sender<Notice>>, StatusCode> {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let subscription = slot
            .as_mut()
            .ok_or(StatusCode::CallTransactionDoesNotExist)?;
        // A dropped request leaves a closed receiver. The next REFER must
        // have its own id, so a late previous success cannot complete it.
        let matches = match notice.id {
            Some(id) => id == subscription.dialog.snapshot().local_cseq,
            None => subscription.first,
        };
        if !matches
            || subscription
                .final_status
                .as_ref()
                .is_none_or(oneshot::Sender::is_closed)
        {
            return Err(StatusCode::CallTransactionDoesNotExist);
        }
        Ok(if notice.terminated {
            subscription.final_status.take()
        } else {
            None
        })
    }
}

impl Notice {
    fn parse(request: &Request) -> Result<Self, StatusCode> {
        let header = |name: &str| {
            let mut values = request
                .headers
                .iter()
                .filter(|header| header.name().eq_ignore_ascii_case(name));
            let value = values.next().ok_or(StatusCode::BadRequest)?;
            if values.next().is_some() {
                return Err(StatusCode::BadRequest);
            }
            Ok(value.value())
        };
        let mut event = header("Event")?.split(';').map(str::trim);
        if !event
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case("refer"))
        {
            return Err(StatusCode::BadEvent);
        }
        let mut id = None;
        for param in event {
            let (name, value) = param.split_once('=').unwrap_or((param, ""));
            if name.trim().eq_ignore_ascii_case("id") {
                if id.is_some() {
                    return Err(StatusCode::BadRequest);
                }
                id = Some(value.trim().parse().map_err(|_| StatusCode::BadRequest)?);
            }
        }
        let main_value = |name| header(name).map(|h| h.split(';').next().unwrap_or("").trim());
        if !main_value("Content-Type")?.eq_ignore_ascii_case("message/sipfrag") {
            return Err(StatusCode::UnsupportedMediaType);
        }
        let state = main_value("Subscription-State")?;
        let terminated = state.eq_ignore_ascii_case("terminated");
        if !terminated
            && !state.eq_ignore_ascii_case("active")
            && !state.eq_ignore_ascii_case("pending")
        {
            return Err(StatusCode::BadRequest);
        }
        let line = request
            .body()
            .split(|b| *b == b'\n')
            .next()
            .unwrap_or_default();
        let mut parts = line
            .strip_suffix(b"\r")
            .unwrap_or(line)
            .split(|b| *b == b' ');
        if parts.next() != Some(b"SIP/2.0") {
            return Err(StatusCode::BadRequest);
        }
        let status = parts
            .next()
            .filter(|s| s.len() == 3 && s.iter().all(u8::is_ascii_digit))
            .and_then(|s| std::str::from_utf8(s).ok()?.parse::<u16>().ok())
            .filter(|code| (100..700).contains(code))
            .ok_or(StatusCode::BadRequest)?;
        Ok(Self {
            id,
            status,
            terminated,
        })
    }
}

/// Flow-local WSS contacts and private TLS socket addresses aren't generally
/// routable by the transferee. Use the consultation's AOR (RFC 5589 §7.5).
pub(super) fn target(dialog: &InviteDialog) -> Result<String> {
    ensure!(
        dialog.state().is_confirmed(),
        "consultation must be connected"
    );
    let snapshot = dialog.snapshot();
    let aor = match snapshot.role {
        TransactionRole::Client => snapshot.to.uri,
        TransactionRole::Server => snapshot.from.uri,
    };
    let mut uri = destination_uri(&aor.to_string())?;
    ensure!(
        uri.headers.is_empty(),
        "unexpected consultation URI headers"
    );
    uri.headers
        .push(("Replaces".into(), replaces(&snapshot.id)?));
    uri.headers.push(("Require".into(), "replaces".into()));
    Ok(uri.to_string())
}

fn replaces(id: &DialogId) -> Result<String> {
    // At the target, its local tag is our remote tag, regardless of which
    // side placed the consultation call (RFC 3891 §3).
    for field in [&id.call_id, &id.remote_tag, &id.local_tag] {
        ensure!(
            !field.is_empty() && field.bytes().all(|b| b.is_ascii_graphic() && b != b';'),
            "invalid consultation dialog identifier"
        );
    }
    let value = format!(
        "{};to-tag={};from-tag={}",
        id.call_id, id.remote_tag, id.local_tag
    );
    Ok(url::form_urlencoded::byte_serialize(value.as_bytes()).collect())
}

fn destination_uri(value: &str) -> Result<Uri> {
    let (aor, query) = value
        .split_once('?')
        .map_or((value, None), |(a, q)| (a, Some(q)));
    let mut uri = parse_uri(aor, "transfer destination")?;
    ensure!(
        uri.user().is_some_and(|user| !user.is_empty()),
        "transfer destination needs a user"
    );
    ensure!(
        !value.chars().any(char::is_control)
            && !uri
                .params
                .iter()
                .any(|param| matches!(param, Param::Method(_))),
        "invalid transfer destination"
    );
    if let Some(query) = query {
        // Only accept the two URI headers generated by transfer_target().
        // Don't expose arbitrary SIP request headers to the remote UA.
        let mut pairs = url::form_urlencoded::parse(query.as_bytes());
        let (name, value) = pairs.next().context("missing Replaces")?;
        let (call_id, tags) = value.split_once(";to-tag=").context("missing to-tag")?;
        let (remote_tag, local_tag) = tags.split_once(";from-tag=").context("missing from-tag")?;
        let encoded = replaces(&DialogId {
            call_id: call_id.into(),
            remote_tag: remote_tag.into(),
            local_tag: local_tag.into(),
        })?;
        ensure!(
            name == "Replaces" && query == format!("Replaces={encoded}&Require=replaces"),
            "unsupported transfer URI headers"
        );
        uri.headers.push(("Replaces".into(), encoded));
        uri.headers.push(("Require".into(), "replaces".into()));
    }
    Ok(uri)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_names_the_target_legs_tags_and_escapes_once() -> Result<()> {
        let id = DialogId {
            call_id: "a+b@host.example".into(),
            local_tag: "ours%23".into(),
            remote_tag: "theirs".into(),
        };
        let encoded = replaces(&id)?;
        assert_eq!(
            encoded,
            "a%2Bb%40host.example%3Bto-tag%3Dtheirs%3Bfrom-tag%3Dours%2523"
        );
        let target = format!("sip:200@example.invalid?Replaces={encoded}&Require=replaces");
        assert_eq!(destination_uri(&target)?.to_string(), target);
        Ok(())
    }

    #[test]
    fn transfer_destinations_are_sip_uris_without_unrelated_headers() {
        for destination in [
            "tel:1234",
            "sip:user:password@example.invalid",
            "sip:alice@example.invalid;method=BYE",
            "sip:alice@example.invalid?Subject=hello",
            "sip:alice@example.invalid?Replaces=unrelated",
            "sip:bob@example.invalid\r\nX-Header:bad",
            "sip:example.invalid",
        ] {
            assert!(destination_uri(destination).is_err());
        }
        assert!(destination_uri("sips:+491234@example.invalid:5061").is_ok());
    }

    fn notify(event: &str, state: &str, kind: &str, body: &str) -> Request {
        let wire = format!(
            "NOTIFY sip:test@example.invalid SIP/2.0\r\n\
             Via: SIP/2.0/TLS example.invalid;branch=z9hG4bK-1\r\n\
             From: <sip:remote@example.invalid>;tag=r\r\n\
             To: <sip:test@example.invalid>;tag=l\r\n\
             Call-ID: test\r\nCSeq: 2 NOTIFY\r\n\
             Event: {event}\r\nSubscription-State: {state}\r\n\
             Content-Type: {kind}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        Request::try_from(wire.as_bytes()).unwrap()
    }

    #[test]
    fn notify_requires_a_refer_subscription_and_a_sipfrag_status_line() {
        let request = notify(
            "refer;id=101",
            "terminated;reason=noresource",
            "message/sipfrag;version=2.0",
            "SIP/2.0 603 Decline\r\n",
        );
        let notice = Notice::parse(&request).unwrap();
        assert_eq!(
            (notice.status, notice.id, notice.terminated),
            (603, Some(101), true)
        );
        let progress = notify(
            "refer",
            "active;expires=20",
            "message/sipfrag",
            "SIP/2.0 100 Trying\r\n",
        );
        let notice = Notice::parse(&progress).unwrap();
        assert_eq!(
            (notice.status, notice.id, notice.terminated),
            (100, None, false)
        );
        for request in [
            notify(
                "presence",
                "terminated",
                "message/sipfrag",
                "SIP/2.0 200 OK",
            ),
            notify(
                "refer;id=2;id=3",
                "terminated",
                "message/sipfrag",
                "SIP/2.0 200 OK",
            ),
            notify("refer", "invalid", "message/sipfrag", "SIP/2.0 200 OK"),
            notify("refer", "terminated", "text/plain", "SIP/2.0 200 OK"),
            notify(
                "refer",
                "terminated",
                "message/sipfrag",
                "untrusted\r\nSIP/2.0 200 OK",
            ),
            notify("refer", "terminated", "message/sipfrag", "SIP/2.0 2000 OK"),
        ] {
            assert!(Notice::parse(&request).is_err());
        }
    }
}
