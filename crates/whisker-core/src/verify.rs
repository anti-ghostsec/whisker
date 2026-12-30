//! Interactive verification (the emoji comparison), started by us or by
//! the other side. Progress is reported as [`ClientEvent::Verification`].

use crate::events::ClientEvent;
use crate::profile::AccountId;
use anyhow::{Context, Result, anyhow, bail};
use futures_util::StreamExt;
use matrix_sdk::Client;
use matrix_sdk::encryption::verification::{SasState, SasVerification, VerificationRequest, VerificationRequestState};
use matrix_sdk::ruma::{OwnedUserId, UserId};
use tokio::sync::broadcast;

/// Where a verification stands, for the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyState {
    /// Someone asked to verify with us; accept or decline.
    Incoming { self_verification: bool },
    /// We asked; waiting for them to accept on one of their devices.
    Waiting,
    /// Compare these emojis (symbol, name) with the other screen.
    Emojis(Vec<(String, String)>),
    /// We said they match; waiting for the other side.
    Confirmed,
    Done,
    Cancelled(String),
}

/// How far this session is verified: 2 verified, 1 not (yet), 0 nothing to
/// say (no device keys). Verified means both that the account's keys have
/// signed this session *and* that this session trusts those keys (it got
/// them from the recovery key or an emoji check). A session can have the
/// signature without the trust (after the account's keys were reset, say),
/// and then the SDK refuses to send encrypted messages from it ("your device
/// is not verified"): it mustn't be called verified then.
pub async fn own_session(client: &Client) -> u8 {
    let Ok(Some(device)) = client.encryption().get_own_device().await else { return 0 };
    let trusted = match client.user_id() {
        // What this device knows first; when that isn't trusted, the
        // server is asked again, as its copy of the account's keys may be
        // out of date.
        Some(me) => {
            client.encryption().get_user_identity(me).await.ok().flatten().is_some_and(|i| i.is_verified())
                || client.encryption().request_user_identity(me).await.ok().flatten().is_some_and(|i| i.is_verified())
        }
        None => false,
    };
    if device.is_cross_signed_by_owner() && trusted { 2 } else { 1 }
}

/// What a message that couldn't go out says, in plain words where the SDK's
/// are cryptic; unchanged otherwise.
pub fn explain_send_error(msg: &str) -> String {
    const UNVERIFIED: &str = "Encryption failed because your device is not verified";
    const NO_KEYS: &str = "Encryption failed because cross-signing is not set up on your account";
    if msg.contains(UNVERIFIED) {
        return msg.replace(
            UNVERIFIED,
            "this session doesn't trust your account's keys yet (they may have been reset on another session), so it can't send encrypted messages. To fix it, go to Settings → your account and enter your recovery key under \"Read older encrypted messages\", or verify with another session",
        );
    }
    if msg.contains(NO_KEYS) {
        return msg.replace(NO_KEYS, "your account has no verification keys yet. Set them up in Settings → your account");
    }
    msg.to_owned()
}

/// Why a verification stopped, in plain words where the SDK's are cryptic.
fn explain_cancel(reason: &str) -> String {
    if reason.to_lowercase().contains("mac") {
        return "The two sessions see different keys for your account, so they can't verify each other (\"MAC mismatch\"). If this is your own account, use \"Reset verification\" on the session that can't send (Settings → your account; it needs your account password), then verify your other sessions from it.".to_owned();
    }
    reason.to_owned()
}

/// Whether we've verified `user` (`None`: they have no cross-signing keys,
/// so there's nothing to verify yet).
pub async fn is_verified(client: &Client, user: &UserId) -> Option<bool> {
    client.encryption().request_user_identity(user).await.ok().flatten().map(|i| i.is_verified())
}

/// Starts verifying `user` (our own user id verifies this device against
/// our other sessions).
pub async fn start(client: &Client, tx: &broadcast::Sender<ClientEvent>, account: AccountId, user: &UserId) -> Result<()> {
    let identity = client
        .encryption()
        .request_user_identity(user)
        .await?
        .ok_or_else(|| anyhow!("{user} hasn't set up encryption keys (cross-signing) yet, so there's nothing to verify"))?;
    let request = identity.request_verification().await?;
    let _ = tx.send(event(account, user, request.flow_id(), VerifyState::Waiting));
    tokio::spawn(watch_request(request, tx.clone(), account, client.clone()));
    Ok(())
}

/// Accepts an incoming request.
pub async fn accept(client: &Client, tx: &broadcast::Sender<ClientEvent>, account: AccountId, user: &UserId, flow_id: &str) -> Result<()> {
    let request = client.encryption().get_verification_request(user, flow_id).await.ok_or_else(|| anyhow!("that request has expired"))?;
    request.accept().await?;
    let _ = tx.send(event(account, user, flow_id, VerifyState::Waiting));
    tokio::spawn(watch_request(request, tx.clone(), account, client.clone()));
    Ok(())
}

/// Answers the emoji comparison.
pub async fn confirm(client: &Client, user: &UserId, flow_id: &str, matches: bool) -> Result<()> {
    let sas = client
        .encryption()
        .get_verification(user, flow_id)
        .await
        .and_then(|v| v.sas())
        .ok_or_else(|| anyhow!("that verification has ended"))?;
    if matches { sas.confirm().await? } else { sas.mismatch().await? }
    Ok(())
}

pub async fn cancel(client: &Client, user: &UserId, flow_id: &str) -> Result<()> {
    if let Some(sas) = client.encryption().get_verification(user, flow_id).await.and_then(|v| v.sas()) {
        sas.cancel().await?;
    } else if let Some(req) = client.encryption().get_verification_request(user, flow_id).await {
        req.cancel().await?;
    } else {
        bail!("that verification has already ended");
    }
    Ok(())
}

fn event(account: AccountId, user: &UserId, flow_id: &str, state: VerifyState) -> ClientEvent {
    ClientEvent::Verification { account, user: user.to_owned(), flow_id: flow_id.to_owned(), state }
}

/// Follows a request until it turns into an emoji comparison, finishes or
/// is cancelled.
async fn watch_request(request: VerificationRequest, tx: broadcast::Sender<ClientEvent>, account: AccountId, client: Client) {
    let user: OwnedUserId = request.other_user_id().to_owned();
    let flow = request.flow_id().to_owned();
    let mut states = request.changes();
    // The state may already have moved on before we subscribed.
    let mut next = Some(request.state());
    loop {
        let Some(state) = next.take() else {
            match states.next().await {
                Some(s) => next = Some(s),
                None => return,
            }
            continue;
        };
        match state {
            VerificationRequestState::Ready { .. } if request.we_started() => match request.start_sas().await {
                Ok(Some(sas)) => return watch_sas(sas, flow, tx, account, client).await,
                Ok(None) => {
                    let _ = tx.send(event(account, &user, &flow, VerifyState::Cancelled("their device can't do emoji verification".into())));
                    return;
                }
                Err(e) => {
                    let _ = tx.send(event(account, &user, &flow, VerifyState::Cancelled(e.to_string())));
                    return;
                }
            },
            VerificationRequestState::Transitioned { verification } => {
                if let Some(sas) = verification.sas() {
                    return watch_sas(sas, flow, tx, account, client).await;
                }
            }
            VerificationRequestState::Done => {
                let _ = tx.send(event(account, &user, &flow, VerifyState::Done));
                return;
            }
            VerificationRequestState::Cancelled(info) => {
                let _ = tx.send(event(account, &user, &flow, VerifyState::Cancelled(explain_cancel(info.reason()))));
                return;
            }
            _ => {}
        }
    }
}

async fn watch_sas(sas: SasVerification, flow: String, tx: broadcast::Sender<ClientEvent>, account: AccountId, client: Client) {
    let user: OwnedUserId = sas.other_user_id().to_owned();
    let mut states = sas.changes();
    let mut next = Some(sas.state());
    loop {
        let Some(state) = next.take() else {
            match states.next().await {
                Some(s) => next = Some(s),
                None => return,
            }
            continue;
        };
        let ui = match state {
            // The other side started the comparison: agree to it.
            SasState::Started { .. } => {
                if let Err(e) = sas.accept().await {
                    Some(VerifyState::Cancelled(e.to_string()))
                } else {
                    None
                }
            }
            SasState::KeysExchanged { emojis: Some(e), .. } => Some(VerifyState::Emojis(
                e.emojis.iter().map(|x| (x.symbol.to_owned(), x.description.to_owned())).collect(),
            )),
            SasState::KeysExchanged { emojis: None, .. } => Some(VerifyState::Cancelled("their device only offers number comparison".into())),
            SasState::Confirmed => Some(VerifyState::Confirmed),
            SasState::Done { .. } => {
                // Another of your own devices, checked by you just now: it's
                // handed the account's post-quantum identity (if this one
                // has it), so it needn't have the recovery key entered.
                if client.user_id() == Some(&*user) {
                    let (client, device) = (client.clone(), sas.other_device().device_id().to_owned());
                    tokio::spawn(async move { crate::secure::share_identity(&client, &device).await });
                }
                Some(VerifyState::Done)
            }
            SasState::Cancelled(info) => Some(VerifyState::Cancelled(explain_cancel(info.reason()))),
            _ => None,
        };
        if let Some(s) = ui {
            let end = matches!(s, VerifyState::Done | VerifyState::Cancelled(_));
            let _ = tx.send(event(account, &user, &flow, s));
            if end {
                return;
            }
        }
    }
}

/// The server's "confirm it's you" answer, with the account password.
pub(crate) fn password_auth(client: &Client, password: &str, session: Option<String>) -> Result<matrix_sdk::ruma::api::client::uiaa::AuthData> {
    use matrix_sdk::ruma::api::client::uiaa::{AuthData, Password};
    let user = client.user_id().ok_or_else(|| anyhow!("not signed in"))?.to_owned();
    let mut p = Password::new((&user).into(), password.to_owned());
    p.session = session;
    Ok(AuthData::Password(p))
}

/// Gives an account that has no cross-signing keys yet (a new account) a
/// set, made on this device, which makes this session verified without
/// needing another one. Accounts that already have keys are left alone.
/// `Ok(false)`: the server wants the password and none was given.
pub async fn ensure_identity(client: &Client, password: Option<&str>) -> Result<bool> {
    let enc = client.encryption();
    let Err(e) = enc.bootstrap_cross_signing_if_needed(None).await else { return Ok(true) };
    let Some(info) = e.as_uiaa_response() else { return Err(e.into()) };
    let Some(pw) = password else { return Ok(false) };
    enc.bootstrap_cross_signing_if_needed(Some(password_auth(client, pw, info.session.clone())?)).await?;
    Ok(true)
}

/// Signs this session with the account's keys (it has them, from the
/// recovery key) and sees that the signature holds. The SDK signs once, and
/// says nothing if the session's own keys hadn't reached the server yet
/// (the recovery key entered right after signing in): the signature was
/// lost, and the session stayed unverified and was left out of keys.
pub async fn sign_own_session(client: &Client) -> Result<()> {
    let me = client.user_id().context("not logged in")?;
    let enc = client.encryption();
    for wait in [0u64, 1, 1, 2, 4, 8] {
        tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
        // The server's word on it, signatures included.
        if enc.request_user_identity(me).await.is_err() {
            continue;
        }
        let Some(device) = enc.get_own_device().await? else { continue };
        if device.is_cross_signed_by_owner() {
            return Ok(());
        }
        if let Err(e) = device.verify().await {
            tracing::info!("couldn't sign this session yet: {e}");
        }
        if enc.request_user_identity(me).await.is_ok() && enc.get_own_device().await?.is_some_and(|d| d.is_cross_signed_by_owner()) {
            return Ok(());
        }
    }
    bail!("the recovery key is right, but the server didn't take this session's signature. Try again in a moment")
}

/// Whether this device already knows the account's cross-signing keys,
/// from its own store: no network, so it's instant. `None` when it
/// doesn't know (then [`has_identity`] asks the server).
pub async fn known_identity(client: &Client) -> Option<bool> {
    let me = client.user_id()?;
    match client.encryption().get_user_identity(me).await {
        Ok(Some(_)) => Some(true),
        _ => None,
    }
}

/// Whether the account has cross-signing keys on the server at all. Asks
/// the server every time (a keys query), at most 10 seconds.
pub async fn has_identity(client: &Client) -> bool {
    if known_identity(client).await == Some(true) {
        return true;
    }
    let Some(me) = client.user_id() else { return false };
    let enc = client.encryption();
    let ask = enc.request_user_identity(me);
    matches!(tokio::time::timeout(std::time::Duration::from_secs(10), ask).await, Ok(Ok(Some(_))))
}

/// Replaces the account's cross-signing keys with new ones made here, for
/// when no other session or recovery key is left. Other sessions and
/// people who verified you have to verify again, and the server-side key
/// backup is deleted.
pub async fn reset_identity(client: &Client, password: &str) -> Result<()> {
    use matrix_sdk::encryption::CrossSigningResetAuthType;
    let Some(handle) = client.encryption().recovery().reset_identity().await? else { return Ok(()) };
    let auth = match handle.auth_type() {
        CrossSigningResetAuthType::Uiaa(info) => password_auth(client, password, Some(info.session().to_owned()))?,
        CrossSigningResetAuthType::OAuth(o) => bail!("approve the reset at {} first, then try again", o.approval_url),
    };
    handle.reset(auth).await?;
    Ok(())
}

/// Turns on the recovery key (secret storage plus key backup) and returns
/// it, for the user to write down. `None`: it's already on.
pub async fn enable_recovery(client: &Client) -> Result<Option<String>> {
    use matrix_sdk::encryption::recovery::RecoveryState;
    let r = client.encryption().recovery();
    match r.state() {
        RecoveryState::Enabled => Ok(None),
        // One exists but isn't known here (lost, or made before a reset): a
        // new one replaces it.
        RecoveryState::Incomplete => new_recovery_key(client).await.map(Some),
        _ => {
            let key = r.enable().wait_for_backups_to_upload().await?;
            keep_identity(client, &key).await;
            Ok(Some(key))
        }
    }
}

/// The account's post-quantum identity, kept in the secret storage this
/// recovery key opens (see `secure::adopt_identity`).
async fn keep_identity(client: &Client, key: &str) {
    if let Err(e) = crate::secure::adopt_identity(client, key).await {
        tracing::warn!("couldn't keep this account's post-quantum identity with the recovery key: {e:#}");
    }
}

/// Replaces the account's recovery key with a new one, made here: the old
/// one stops working (one kept from before a reset never worked anyway).
/// Needs this session to hold the account's signing keys, which a verified
/// session gets from the session it verified with, or the new key couldn't
/// unlock them.
pub async fn new_recovery_key(client: &Client) -> Result<String> {
    let complete = client.encryption().cross_signing_status().await.is_some_and(|s| s.is_complete());
    if !complete {
        bail!("this session doesn't hold your account's signing keys yet. Verify it with another session first (or wait a minute after verifying), then try again");
    }
    let key = client.encryption().recovery().reset_key().await?;
    keep_identity(client, &key).await;
    Ok(key)
}

/// Whether a recovery key is set up and unlocked on this session.
pub fn recovery_on(client: &Client) -> bool {
    client.encryption().recovery().state() == matrix_sdk::encryption::recovery::RecoveryState::Enabled
}

/// Marks `other` verified by `client`'s user, without the emoji check:
/// for your own accounts on this device, which can't fool each other.
/// Needs this session to hold the user-signing key.
pub async fn vouch(client: &Client, other: &UserId) -> Result<()> {
    let can = client.encryption().cross_signing_status().await.is_some_and(|s| s.has_user_signing);
    if !can || client.user_id() == Some(other) {
        return Ok(());
    }
    if let Some(id) = client.encryption().request_user_identity(other).await?
        && !id.is_verified()
    {
        id.verify().await?;
    }
    Ok(())
}

#[cfg(test)]
mod send_error_tests {
    #[test]
    fn unverified_sends_say_how_to_fix_it() {
        let m = super::explain_send_error("couldn't send: Encryption failed because your device is not verified");
        assert!(m.starts_with("couldn't send: this session doesn't trust"));
        assert!(m.contains("recovery key"));
        assert_eq!(super::explain_send_error("timed out"), "timed out");
    }
}
