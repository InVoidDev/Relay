//! Keeps one host in the state the user asked for.

use super::connect::connect;
use super::*;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

/// Supplies the current route and credentials, which may need an unlocked vault.
#[async_trait]
pub trait RouteSource: Send + Sync {
    async fn route(&self, host: &str) -> Result<Vec<(HostProfile, Credentials)>, SshError>;
    /// A profile without a chosen method was signed in to like this.
    fn learned(&self, _host: &str, _auth: Auth) {}
}

/// Runs until `want` is dropped. Each new value means "connect" or "disconnect";
/// sending `true` again forces an immediate retry.
pub async fn supervise(
    m: Arc<SshMachine>,
    source: Arc<dyn RouteSource>,
    known: KnownHosts,
    prompter: Arc<dyn Prompter>,
    mut want: watch::Receiver<bool>,
) {
    let id = crate::machine::Machine::id(&*m).0.clone();
    let mut failures = 0u32;
    let mut was_online = false;
    loop {
        if !*want.borrow_and_update() {
            if let Ok(c) = m.conn() {
                c.close().await;
            }
            m.set_conn(None);
            (failures, was_online) = (0, false);
            // Keep an error visible until the next attempt.
            m.state.send_if_modified(|s| {
                let change = !matches!(s, ConnState::Offline { .. });
                if change { *s = ConnState::Offline { error: None }; }
                change
            });
            if want.changed().await.is_err() { return; }
            continue;
        }
        m.state.send_replace(ConnState::Connecting);
        let attempt = async {
            let route = source.route(&id).await?;
            let auto = route.last().is_some_and(|r| r.0.auto_reconnect);
            connect(&route, &known, &prompter).await.map(|c| (c, auto))
        };
        let result = tokio::select! {
            r = attempt => r,
            // The user cancelled or restarted the attempt.
            c = want.changed() => { if c.is_err() { return; } continue; }
        };
        let (error, auto) = match result {
            Ok((mut c, auto)) => {
                for (host, auth) in std::mem::take(&mut c.learned) { source.learned(&host, auth); }
                let c = Arc::new(c);
                m.set_conn(Some(c.clone()));
                m.state.send_replace(ConnState::Online);
                (failures, was_online) = (0, true);
                tokio::select! {
                    _ = c.wait_closed() => {}
                    r = want.changed() => {
                        c.close().await;
                        m.set_conn(None);
                        if r.is_err() { return; }
                        continue;
                    }
                }
                m.set_conn(None);
                ("connection lost".to_owned(), auto)
            }
            Err(e) => {
                failures += 1;
                // A first connection that fails is reported, not retried.
                (e.to_string(), was_online && !e.is_permanent())
            }
        };
        if !auto {
            m.state.send_replace(ConnState::Offline { error: Some(error) });
            if want.changed().await.is_err() { return; }
            continue;
        }
        let wait = if failures == 0 { 1 } else { (1u64 << failures.min(5)).min(30) };
        m.state.send_replace(ConnState::Retrying { error, wait });
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
            r = want.changed() => if r.is_err() { return; }
        }
    }
}
