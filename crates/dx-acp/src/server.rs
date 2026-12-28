//! Shared connection state: open sessions, negotiated client capabilities, and
//! deduplicated stderr warnings.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use dx_core::policy::Mode;
use dx_session::state::StatePaths;

use crate::session::{SessionState, close_session};

/// Options resolved by the binary before `dx acp` starts serving.
#[derive(Debug, Clone)]
pub struct AcpOptions {
    pub paths: StatePaths,
    pub config: Option<PathBuf>,
    pub model: Option<String>,
    pub mode: Option<Mode>,
    pub trust_project: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ClientInfo {
    pub(crate) elicitation_form: bool,
    pub(crate) plan_supported: bool,
}

pub(crate) struct Server {
    pub(crate) options: AcpOptions,
    sessions: Mutex<HashMap<String, Arc<SessionState>>>,
    client: Mutex<ClientInfo>,
    printed_warnings: Mutex<HashSet<String>>,
}

impl Server {
    pub(crate) fn new(options: AcpOptions) -> Self {
        Self {
            options,
            sessions: Mutex::new(HashMap::new()),
            client: Mutex::new(ClientInfo::default()),
            printed_warnings: Mutex::new(HashSet::new()),
        }
    }

    pub(crate) fn set_client_info(&self, info: ClientInfo) {
        *self.client.lock().expect("client info lock") = info;
    }

    pub(crate) fn client_info(&self) -> ClientInfo {
        *self.client.lock().expect("client info lock")
    }

    pub(crate) fn has_session(&self, session_id: &str) -> bool {
        self.sessions
            .lock()
            .expect("sessions lock")
            .contains_key(session_id)
    }

    pub(crate) fn get_session(&self, session_id: &str) -> Option<Arc<SessionState>> {
        self.sessions
            .lock()
            .expect("sessions lock")
            .get(session_id)
            .cloned()
    }

    pub(crate) fn insert_session(&self, session: Arc<SessionState>) -> Option<Arc<SessionState>> {
        self.sessions
            .lock()
            .expect("sessions lock")
            .insert(session.id.clone(), session)
    }

    pub(crate) fn remove_session(&self, session_id: &str) -> Option<Arc<SessionState>> {
        self.sessions
            .lock()
            .expect("sessions lock")
            .remove(session_id)
    }

    pub(crate) fn all_sessions(&self) -> Vec<Arc<SessionState>> {
        self.sessions
            .lock()
            .expect("sessions lock")
            .drain()
            .map(|(_, session)| session)
            .collect()
    }

    pub(crate) fn print_warnings(&self, warnings: &[String]) {
        let mut printed = self.printed_warnings.lock().expect("warning lock");

        for warning in warnings {
            if printed.insert(warning.clone()) {
                eprintln!("dx: warning: {warning}");
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn printed_warnings(&self) -> HashSet<String> {
        self.printed_warnings.lock().expect("warning lock").clone()
    }

    pub(crate) async fn shutdown_all(&self) {
        let sessions = self.all_sessions();

        for session in sessions {
            if close_session(&session).await.is_err() {
                self.print_warnings(&[format!(
                    "failed to close session {}; changes may not have been saved",
                    session.id
                )]);
            }
        }
    }
}
