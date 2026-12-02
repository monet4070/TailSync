use std::time::{SystemTime, UNIX_EPOCH};

use super::*;

impl PairingManager {
    pub fn new(settings: Arc<Mutex<Settings>>, identity: Arc<DeviceIdentity>) -> Arc<Self> {
        Self::with_policy(
            settings,
            identity,
            DEFAULT_PAIRING_WINDOW,
            DEFAULT_MAX_FAILURES,
            true,
        )
    }

    pub(crate) fn with_policy(
        settings: Arc<Mutex<Settings>>,
        identity: Arc<DeviceIdentity>,
        window_duration: Duration,
        max_failures: u8,
        persist_trust: bool,
    ) -> Arc<Self> {
        Self::with_store(
            settings,
            identity,
            window_duration,
            max_failures,
            persist_trust,
            None,
        )
    }

    /// A manager whose pending-pairing store is the file at `path`. A restart is
    /// then testable by building a second manager over the same file, which is
    /// the only way to tell "the note survived" from "the note was in memory".
    ///
    /// `cfg(test)` and not `test-support`: the only callers are this crate's own
    /// tests, and a build that enables `test-support` but never calls it reports
    /// it as dead code.
    #[cfg(test)]
    #[doc(hidden)]
    pub(crate) fn with_pending_store_at(
        settings: Arc<Mutex<Settings>>,
        identity: Arc<DeviceIdentity>,
        path: std::path::PathBuf,
    ) -> Arc<Self> {
        Self::with_store(
            settings,
            identity,
            DEFAULT_PAIRING_WINDOW,
            DEFAULT_MAX_FAILURES,
            false,
            Some(path),
        )
    }

    fn with_store(
        settings: Arc<Mutex<Settings>>,
        identity: Arc<DeviceIdentity>,
        window_duration: Duration,
        max_failures: u8,
        persist_trust: bool,
        store_path: Option<std::path::PathBuf>,
    ) -> Arc<Self> {
        let (window_signal, _) = watch::channel(false);
        Arc::new(Self {
            state: Mutex::new(PairingState {
                enabled: false,
                phase: PairingPhase::Disabled,
                deadline: None,
                expires_at: None,
                failed_attempts: 0,
                peer: None,
                error: None,
                failure_kind: None,
                generation: 0,
                session_id: 0,
                verification_deadline: None,
                control: None,
                session_direction: None,
                manual: None,
                cancelled_manual_ids: Default::default(),
            }),
            settings,
            identity,
            window_signal,
            window_duration,
            max_failures,
            persist_trust,
            pending: Mutex::new(match store_path {
                Some(path) => PendingTrustStore::load_from_path(&path),
                None if persist_trust => PendingTrustStore::load(),
                None => PendingTrustStore::in_memory(),
            }),
            #[cfg(test)]
            promotion_gate: Mutex::new(None),
        })
    }

    pub async fn enable(self: &Arc<Self>) -> PairingStatus {
        self.open_window().await;
        self.status().await
    }

    async fn open_window(self: &Arc<Self>) {
        let (old_control, generation, deadline) = {
            let mut state = self.state.lock().await;
            let old_control = state.control.take();
            let deadline = self.open_window_locked(&mut state);
            (old_control, state.generation, deadline)
        };
        if let Some(control) = old_control {
            let _ = control.send(PairingAction::Cancel).await;
        }
        self.schedule_expiration(generation, deadline);
    }

    fn open_window_locked(&self, state: &mut PairingState) -> Instant {
        let deadline = Instant::now() + self.window_duration;
        state.enabled = true;
        state.phase = PairingPhase::Waiting;
        state.deadline = Some(deadline);
        state.expires_at = Some(unix_timestamp_after(self.window_duration));
        state.failed_attempts = 0;
        state.peer = None;
        state.error = None;
        state.failure_kind = None;
        state.generation = state.generation.wrapping_add(1);
        state.session_id = state.session_id.wrapping_add(1);
        state.session_direction = None;
        state.verification_deadline = None;
        state.manual = None;
        self.window_signal.send_replace(true);
        if crate::diagnostics::is_collected() {
            crate::diagnostics::record(crate::diagnostics::Record {
                event: crate::diagnostics::Event::PairingWindowOpened,
                peer: None,
                session: None,
                error: None,
            });
        }

        deadline
    }

    pub async fn begin_manual_handshake(
        self: &Arc<Self>,
        client_id: Option<&str>,
    ) -> Result<ManualPairingAttempt, PairingFailure> {
        let client_id = client_id.map(manual_client_id).transpose()?;
        let mut state = self.state.lock().await;
        if client_id
            .as_ref()
            .is_some_and(|id| state.cancelled_manual_ids.contains(id))
        {
            return Err(manual_cancelled());
        }
        if !interface_allowed_in_mode(&self.settings.lock().await.connection_mode, "lan") {
            return Err(PairingFailure::new(
                PairingFailureKind::InvalidArgument,
                "Manual LAN pairing is unavailable in the selected connection mode",
            ));
        }
        if state.control.is_some()
            || state.phase == PairingPhase::Handshaking
            || state.manual.is_some()
        {
            return Err(PairingError::AlreadyInProgress.into());
        }
        let owns_window = !state.enabled;
        if owns_window {
            let deadline = self.open_window_locked(&mut state);
            self.schedule_expiration(state.generation, deadline);
        }
        state.session_id = state.session_id.wrapping_add(1);
        let serial = state.session_id;
        let (lifetime, ended) = watch::channel(None);
        state.manual = Some(ManualPairingState {
            serial,
            client_id,
            owns_window,
            installed_session: None,
            _lifetime: lifetime,
        });
        Self::mark_handshaking(&mut state);
        Ok(ManualPairingAttempt { serial, ended })
    }

    pub async fn fail_manual_handshake(
        &self,
        attempt: &ManualPairingAttempt,
        failure: &PairingFailure,
    ) {
        let mut state = self.state.lock().await;
        if state
            .manual
            .as_ref()
            .is_some_and(|manual| manual.serial == attempt.serial)
        {
            self.finish_manual_locked(&mut state, failure);
        }
    }

    /// Terminate an in-flight or active manual LAN pairing only if the
    /// current connection mode disallows it. Settings updates may complete
    /// their follow-up work out of order, so do not use a caller's snapshot.
    pub async fn cancel_manual_lan_if_disallowed(&self) {
        let mut state = self.state.lock().await;
        if state.manual.is_none() {
            return;
        }
        let settings = self.settings.lock().await;
        if interface_allowed_in_mode(&settings.connection_mode, "lan") {
            return;
        }
        let failure = PairingFailure::new(
            PairingFailureKind::InvalidArgument,
            "Manual LAN pairing is unavailable in the selected connection mode",
        );
        self.finish_manual_locked(&mut state, &failure);
    }

    fn remember_cancelled_manual_id(state: &mut PairingState, client_id: String) {
        if !state.cancelled_manual_ids.contains(&client_id) {
            if state.cancelled_manual_ids.len() >= 32 {
                state.cancelled_manual_ids.pop_front();
            }
            state.cancelled_manual_ids.push_back(client_id);
        }
    }

    pub async fn cancel_manual_handshake(
        &self,
        client_id: &str,
    ) -> Result<PairingStatus, PairingFailure> {
        let client_id = manual_client_id(client_id)?;
        {
            let mut state = self.state.lock().await;
            Self::remember_cancelled_manual_id(&mut state, client_id.clone());
            if state
                .manual
                .as_ref()
                .and_then(|manual| manual.client_id.as_ref())
                == Some(&client_id)
            {
                self.finish_manual_locked(&mut state, &manual_cancelled());
            }
        }
        Ok(self.status().await)
    }

    /// Cancel only the displayed pairing session matching `session_id`. If
    /// another session has already replaced it, preserve the active session
    /// instead of falling back to a global cancel.
    pub async fn cancel_session(&self, session_id: u64) -> PairingStatus {
        let (control, closed_window) = {
            let mut state = self.state.lock().await;
            if state.phase == PairingPhase::Paired
                || state.session_id != session_id
                || state.control.is_none()
            {
                drop(state);
                return self.status().await;
            }
            if state
                .manual
                .as_ref()
                .is_some_and(|manual| manual.installed_session == Some(session_id))
            {
                if let Some(client_id) = state
                    .manual
                    .as_ref()
                    .and_then(|manual| manual.client_id.clone())
                {
                    Self::remember_cancelled_manual_id(&mut state, client_id);
                }
                self.finish_manual_locked(&mut state, &manual_cancelled());
                (None, false)
            } else {
                let control = state.control.take();
                state.enabled = false;
                state.phase = PairingPhase::Cancelled;
                state.deadline = None;
                state.expires_at = None;
                state.peer = None;
                state.error = Some("Pairing was cancelled".to_string());
                state.failure_kind = Some(PairingFailureKind::Cancelled);
                state.generation = state.generation.wrapping_add(1);
                state.session_id = state.session_id.wrapping_add(1);
                state.session_direction = None;
                state.verification_deadline = None;
                state.manual = None;
                self.window_signal.send_replace(false);
                (control, true)
            }
        };
        if closed_window && crate::diagnostics::is_collected() {
            crate::diagnostics::record(crate::diagnostics::Record {
                event: crate::diagnostics::Event::PairingWindowClosed,
                peer: None,
                session: None,
                error: None,
            });
        }
        if let Some(control) = control {
            let _ = control.send(PairingAction::Cancel).await;
        }
        self.status().await
    }

    fn finish_manual_locked(&self, state: &mut PairingState, failure: &PairingFailure) {
        let Some(manual) = state.manual.take() else {
            return;
        };
        let _ = manual._lifetime.send_replace(Some(failure.clone()));
        if state.control.is_some() && manual.installed_session != Some(state.session_id) {
            return;
        }
        if let Some(control) = state.control.take() {
            let _ = control.try_send(PairingAction::Cancel);
        }
        state.phase = if manual.owns_window {
            self.close_manual_window_locked(state);
            if failure.kind() == PairingFailureKind::Cancelled {
                PairingPhase::Cancelled
            } else {
                PairingPhase::Disabled
            }
        } else {
            PairingPhase::Waiting
        };
        state.peer = None;
        state.session_direction = None;
        state.verification_deadline = None;
        state.session_id = state.session_id.wrapping_add(1);
        state.error = Some(failure.to_string());
        state.failure_kind = Some(failure.kind());
    }

    fn close_manual_window_locked(&self, state: &mut PairingState) {
        state.enabled = false;
        state.deadline = None;
        state.expires_at = None;
        state.generation = state.generation.wrapping_add(1);
        self.window_signal.send_replace(false);
    }

    fn release_manual_session_locked(
        &self,
        state: &mut PairingState,
        session_id: Option<u64>,
    ) -> bool {
        if session_id.is_none()
            || state
                .manual
                .as_ref()
                .is_none_or(|manual| manual.installed_session != session_id)
        {
            return false;
        }
        if state.manual.take().is_some_and(|manual| manual.owns_window) {
            self.close_manual_window_locked(state);
            return true;
        }
        false
    }

    fn schedule_expiration(self: &Arc<Self>, generation: u64, deadline: Instant) {
        let manager = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            if let Some(manager) = manager.upgrade() {
                manager.expire(generation).await;
            }
        });
    }

    pub async fn status(&self) -> PairingStatus {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        let state = self.state.lock().await;
        let settings = self.settings.lock().await;
        let pending = self.pending.lock().await;
        PairingStatus {
            pairing_enabled: state.enabled,
            phase: state.phase,
            expires_at: state
                .verification_deadline
                .map(|deadline| {
                    unix_timestamp_after(deadline.saturating_duration_since(Instant::now()))
                })
                .or(state.expires_at),
            remaining_seconds: state
                .verification_deadline
                .or(state.deadline)
                .map(|deadline| deadline.saturating_duration_since(Instant::now()).as_secs())
                .unwrap_or(0),
            failed_attempts: state.failed_attempts,
            max_failures: self.max_failures,
            peer: state.peer.clone(),
            error: state.error.clone(),
            failure_kind: state.failure_kind,
            pending: pending
                .records()
                .iter()
                .filter(|record| record.phase != PendingTrustPhase::Completed)
                .map(|record| PendingPairingSummary {
                    hostname: record.hostname.clone(),
                    address: record.address.clone(),
                    interface: record.interface.clone(),
                    fingerprint: STANDARD
                        .decode(&record.public_key)
                        .map(|key| crate::identity::fingerprint(&key))
                        .unwrap_or_default(),
                    locally_trusted: settings.trusted_peer_keys.get(&record.hostname)
                        == Some(&record.public_key),
                })
                .collect(),
            pending_store_unavailable: !pending.is_writable(),
        }
    }

    pub async fn is_enabled(&self) -> bool {
        self.state.lock().await.enabled
    }

    pub fn subscribe_window(&self) -> watch::Receiver<bool> {
        self.window_signal.subscribe()
    }

    pub async fn begin_handshake(&self) -> Result<(), PairingError> {
        let mut state = self.state.lock().await;
        if !state.enabled {
            return Err(PairingError::WindowClosed);
        }
        if state.control.is_some() || state.manual.is_some() {
            return Err(PairingError::AlreadyInProgress);
        }
        Self::mark_handshaking(&mut state);
        Ok(())
    }

    fn mark_handshaking(state: &mut PairingState) {
        state.phase = PairingPhase::Handshaking;
        state.error = None;
        state.failure_kind = None;
        if crate::diagnostics::is_collected() {
            crate::diagnostics::record(crate::diagnostics::Record {
                event: crate::diagnostics::Event::PairingHandshakeStarted,
                peer: None,
                session: None,
                error: None,
            });
        }
    }

    #[doc(hidden)]
    pub async fn install_session(
        self: &Arc<Self>,
        pending: PendingPairing,
    ) -> Result<(), PairingError> {
        self.install_session_inner(pending, None).await
    }

    pub async fn install_manual_session(
        self: &Arc<Self>,
        attempt: &ManualPairingAttempt,
        pending: PendingPairing,
    ) -> Result<(), PairingError> {
        self.install_session_inner(pending, Some(attempt.serial))
            .await
    }

    async fn install_session_inner(
        self: &Arc<Self>,
        mut pending: PendingPairing,
        manual_serial: Option<u64>,
    ) -> Result<(), PairingError> {
        if pending.remote_public_key == self.identity.public_key() {
            return Err(PairingError::SelfPairing);
        }
        if !matches!(pending.interface.as_str(), "lan" | "iroh" | "tailscale") {
            return Err(PairingError::InvalidInterface);
        }
        let verification_code = derive_verification_code(
            &pending.handshake_hash,
            self.identity.public_key(),
            &pending.remote_public_key,
        )
        .map_err(PairingError::Verification)?;
        let fingerprint = crate::identity::fingerprint(&pending.remote_public_key);
        let (control, receiver) = mpsc::channel(4);
        let install = {
            let mut state = self.state.lock().await;
            let mode_allowed = interface_allowed_in_mode(
                &self.settings.lock().await.connection_mode,
                &pending.interface,
            );
            let old_control = if !mode_allowed {
                Err(PairingError::ModeDisallowed)
            } else if !state.enabled {
                Err(PairingError::WindowClosed)
            } else if manual_serial.is_some_and(|serial| {
                state
                    .manual
                    .as_ref()
                    .is_none_or(|manual| manual.serial != serial)
            }) {
                Err(PairingError::SessionClosed)
            } else if (manual_serial.is_some() || state.manual.is_some())
                && state.control.is_some()
                && state
                    .peer
                    .as_ref()
                    .is_some_and(|peer| peer.fingerprint != fingerprint)
            {
                Err(PairingError::AlreadyInProgress)
            } else if let Some(existing_direction) = state.session_direction {
                if state.control.is_none() {
                    state.session_direction = None;
                    state.verification_deadline = None;
                    Ok(None)
                } else if state.peer.as_ref().is_some_and(|peer| peer.local_confirmed) {
                    // Once the user confirmed this code, neither a same-
                    // direction request nor glare arbitration may replace it.
                    Err(PairingError::AlreadyInProgress)
                } else if existing_direction == pending.direction {
                    Ok(state.control.take())
                } else if pending.direction == self.preferred_direction(&pending.remote_public_key)
                {
                    // Both peers may open an outbound and inbound session at
                    // the same time. Keep the globally deterministic side:
                    // the lexicographically smaller identity keeps outbound,
                    // the larger identity keeps inbound.
                    Ok(state.control.take())
                } else {
                    Err(PairingError::GlareSuperseded)
                }
            } else if state.control.is_some() {
                // Older callers/tests may have installed a control channel
                // without direction metadata. Preserve the single-session
                // invariant rather than guessing at arbitration state.
                Err(PairingError::AlreadyInProgress)
            } else {
                Ok(None)
            };
            old_control.map(|old_control| {
                state.session_id = state.session_id.wrapping_add(1);
                let session_id = state.session_id;
                if let Some(manual) = &mut state.manual {
                    if manual_serial == Some(manual.serial) {
                        manual.installed_session = Some(session_id);
                    } else if manual.installed_session.is_some() {
                        state.manual = None;
                    }
                }
                state.phase = PairingPhase::Verification;
                state.verification_deadline = Some(
                    state
                        .deadline
                        .unwrap_or_else(Instant::now)
                        .min(Instant::now() + PAIRING_SESSION_TIMEOUT),
                );
                state.peer = Some(PairingPeerStatus {
                    hostname: pending.hostname.clone(),
                    address: pending.address.clone(),
                    fingerprint,
                    verification_code,
                    local_confirmed: false,
                    remote_confirmed: false,
                    session_id: Some(session_id),
                });
                state.error = None;
                state.failure_kind = None;
                state.control = Some(control);
                state.session_direction = Some(pending.direction);
                (old_control, session_id)
            })
        };
        let (old_control, session_id) = match install {
            Ok((old_control, session_id)) => (old_control, session_id),
            Err(error) => {
                let _ = pending.connection.shutdown().await;
                return Err(error);
            }
        };

        if let Some(old_control) = old_control {
            let _ = old_control.send(PairingAction::Cancel).await;
        }

        let manager = self.clone();
        tokio::spawn(async move {
            manager.run_session(session_id, pending, receiver).await;
        });
        Ok(())
    }

    fn preferred_direction(&self, remote_public_key: &[u8]) -> PairingDirection {
        if self.identity.public_key() < remote_public_key {
            PairingDirection::Outbound
        } else {
            PairingDirection::Inbound
        }
    }

    pub async fn confirm(&self) -> Result<PairingStatus, PairingError> {
        let control = {
            let state = self.state.lock().await;
            if !matches!(
                state.phase,
                PairingPhase::Verification | PairingPhase::WaitingForPeer
            ) {
                return Err(PairingError::NoVerification);
            }
            state.control.clone().ok_or(PairingError::SessionInactive)?
        };
        control
            .send(PairingAction::Confirm)
            .await
            .map_err(|_| PairingError::SessionInactive)?;
        Ok(self.status().await)
    }

    pub async fn cancel(&self) -> PairingStatus {
        let control = {
            let mut state = self.state.lock().await;
            // Once trust is committed, cancelling transport cleanup is not a
            // revocation. The caller must use revoke_peer to remove that trust.
            if state.phase == PairingPhase::Paired {
                drop(state);
                return self.status().await;
            }
            let control = state.control.take();
            state.enabled = false;
            state.phase = PairingPhase::Cancelled;
            state.deadline = None;
            state.expires_at = None;
            state.error = Some("Pairing was cancelled".to_string());
            state.failure_kind = Some(PairingFailureKind::Cancelled);
            state.generation = state.generation.wrapping_add(1);
            state.session_id = state.session_id.wrapping_add(1);
            state.session_direction = None;
            state.verification_deadline = None;
            state.manual = None;
            self.window_signal.send_replace(false);
            control
        };
        if crate::diagnostics::is_collected() {
            crate::diagnostics::record(crate::diagnostics::Record {
                event: crate::diagnostics::Event::PairingWindowClosed,
                peer: None,
                session: None,
                error: None,
            });
        }
        if let Some(control) = control {
            let _ = control.send(PairingAction::Cancel).await;
        }
        self.status().await
    }

    pub async fn record_failure(&self, error: impl Into<String>) {
        self.record_failure_for_session(None, None, error.into())
            .await;
    }

    /// Record a charged (lockout-counting) failure with an explicit kind. The
    /// message is stored verbatim next to the kind, so a shell that only reads
    /// `error` sees exactly what it saw before the classification existed.
    pub async fn record_failure_classified(&self, failure: PairingFailure) {
        self.record_failure_for_session(None, Some(failure.kind()), failure.into_message())
            .await;
    }

    async fn record_failure_for_session(
        &self,
        session_id: Option<u64>,
        failure_kind: Option<PairingFailureKind>,
        error: String,
    ) {
        let mut state = self.state.lock().await;
        if !state.enabled
            || session_id.is_some_and(|id| state.session_id != id)
            || (session_id.is_none() && state.manual.is_some())
        {
            return;
        }
        let owned_window_closed = self.release_manual_session_locked(&mut state, session_id);
        state.failed_attempts = state.failed_attempts.saturating_add(1);
        state.peer = None;
        state.control = None;
        state.session_direction = None;
        state.verification_deadline = None;
        let message = error;
        state.error = Some(message.clone());
        state.failure_kind = failure_kind;
        log::warn!("Pairing failed ({failure_kind:?}): {message}");
        if crate::diagnostics::is_collected() {
            crate::diagnostics::record(crate::diagnostics::Record {
                event: crate::diagnostics::Event::PairingFailed,
                peer: None,
                session: None,
                error: crate::diagnostics::error_ref("PairingError::record_failure", &message),
            });
        }
        if owned_window_closed {
            state.phase = PairingPhase::Disabled;
        } else if state.failed_attempts >= self.max_failures {
            state.enabled = false;
            state.phase = PairingPhase::Locked;
            state.deadline = None;
            state.expires_at = None;
            state.generation = state.generation.wrapping_add(1);
            state.manual = None;
            self.window_signal.send_replace(false);
        } else {
            state.phase = PairingPhase::Waiting;
        }
    }

    /// Record a recoverable pairing failure without consuming the lockout
    /// budget. Network unavailability, local cancellation, and a competing
    /// connection are not evidence of an invalid credential.
    pub async fn record_non_ban_failure(&self, error: impl Into<String>) {
        self.record_non_ban_failure_for_session(None, None, error.into())
            .await;
    }

    /// Recoverable-failure counterpart of [`Self::record_failure_classified`]:
    /// the lockout budget is untouched, only the kind is added.
    pub async fn record_non_ban_failure_classified(&self, failure: PairingFailure) {
        self.record_non_ban_failure_for_session(None, Some(failure.kind()), failure.into_message())
            .await;
    }

    async fn record_non_ban_failure_for_session(
        &self,
        session_id: Option<u64>,
        failure_kind: Option<PairingFailureKind>,
        message: String,
    ) {
        let mut state = self.state.lock().await;
        if !state.enabled
            || session_id.is_some_and(|id| state.session_id != id)
            || (session_id.is_none() && state.manual.is_some())
        {
            return;
        }
        let owned_window_closed = self.release_manual_session_locked(&mut state, session_id);
        state.peer = None;
        state.control = None;
        state.session_direction = None;
        state.verification_deadline = None;
        state.phase = if owned_window_closed {
            PairingPhase::Disabled
        } else {
            PairingPhase::Waiting
        };
        state.error = Some(message.clone());
        state.failure_kind = failure_kind;
        log::warn!("Pairing session ended ({failure_kind:?}): {message}");
        state.session_id = state.session_id.wrapping_add(1);
        if crate::diagnostics::is_collected() {
            crate::diagnostics::record(crate::diagnostics::Record {
                event: crate::diagnostics::Event::PairingFailed,
                peer: None,
                session: None,
                error: crate::diagnostics::error_ref(
                    "PairingError::record_non_ban_failure",
                    &message,
                ),
            });
        }
    }

    pub(super) async fn expire(self: &Arc<Self>, generation: u64) {
        let control = {
            let mut state = self.state.lock().await;
            if !state.enabled || state.generation != generation {
                return;
            }
            let control = state.control.take();
            state.enabled = false;
            state.phase = PairingPhase::TimedOut;
            state.deadline = None;
            state.expires_at = None;
            state.peer = None;
            state.error = Some(
                if control.is_some() {
                    "Pairing session timed out"
                } else {
                    "Pairing window timed out"
                }
                .to_string(),
            );
            state.failure_kind = Some(PairingFailureKind::TimedOut);
            state.generation = state.generation.wrapping_add(1);
            state.session_id = state.session_id.wrapping_add(1);
            state.session_direction = None;
            state.verification_deadline = None;
            state.manual = None;
            self.window_signal.send_replace(false);
            control
        };
        if let Some(control) = control {
            let _ = control.send(PairingAction::Cancel).await;
        }
    }

    async fn run_session(
        self: Arc<Self>,
        session_id: u64,
        pending: PendingPairing,
        mut receiver: mpsc::Receiver<PairingAction>,
    ) {
        if pending
            .connection
            .negotiated_capabilities()
            .pairing_commit_proof
        {
            self.run_commit_session(session_id, pending, receiver).await;
            return;
        }
        let PendingPairing {
            mut connection,
            hostname,
            remote_public_key,
            address,
            interface,
            mut remote_invite,
            ..
        } = pending;
        let deadline = {
            let state = self.state.lock().await;
            state
                .verification_deadline
                .or(state.deadline)
                .unwrap_or_else(Instant::now)
        };
        // The user-controlled pairing window may stay open for two minutes,
        // but an unauthenticated connection must not occupy the sole
        // verification slot for that entire time. The window expiration task
        // still owns the outer lifetime; this shorter deadline only releases
        // the current session and returns the window to Waiting.
        let timeout = tokio::time::sleep_until(deadline);
        tokio::pin!(timeout);
        let mut local_confirmed = false;
        let mut remote_confirmed = false;
        let mut local_persisted = false;
        let mut remote_persisted = false;

        loop {
            tokio::select! {
                action = receiver.recv() => match action {
                    Some(PairingAction::Confirm) if !local_confirmed => {
                        let Ok(frame) = Frame::try_new(Command::PairingConfirm, 0, 0, Vec::new()) else {
                            self.fail_session_non_ban_classified(
                                session_id,
                                PairingFailure::new(PairingFailureKind::Unknown, "Could not construct pairing confirmation"),
                            ).await;
                            return;
                        };
                        if let Err(error) = connection.write_frame(&frame).await {
                            self.fail_session_non_ban_classified(
                                session_id,
                                PairingFailure::from_boxed(error).with_context("Could not confirm pairing: "),
                            ).await;
                            return;
                        }
                        local_confirmed = true;
                        self.set_confirmation(session_id, true, remote_confirmed).await;
                    }
                    Some(PairingAction::Confirm) => {}
                    Some(PairingAction::Cancel) => {
                        if let Ok(frame) = Frame::try_new(Command::PairingCancel, 0, 0, Vec::new()) {
                            let _ = connection.write_frame(&frame).await;
                        }
                        return;
                    }
                    None => return,
                },
                result = connection.read_frame() => match result {
                    Ok(frame) if frame.command == Command::PairingConfirm => {
                        remote_confirmed = true;
                        self.set_confirmation(session_id, local_confirmed, true).await;
                    }
                    Ok(frame) if frame.command == Command::PairingPersisted => {
                        if !remote_confirmed {
                            self.fail_session_on_protocol_error(
                                session_id,
                                local_confirmed,
                                "Received pairing completion before confirmation".to_string(),
                            )
                            .await;
                            return;
                        }
                        remote_persisted = true;
                    }
                    Ok(frame) if frame.command == Command::PairingCancel => {
                        self.fail_session_non_ban_classified(
                            session_id,
                            PairingFailure::new(PairingFailureKind::Cancelled, "The other device cancelled pairing"),
                        ).await;
                        return;
                    }
                    Ok(frame) if frame.command == Command::PeerError => {
                        // Peer-supplied bytes are classified only by the handshake
                        // layer's wire-boundary helper, never by scanning local text.
                        self.fail_session_non_ban_classified(
                            session_id,
                            PairingFailure::from_peer_error(&String::from_utf8_lossy(&frame.payload)),
                        ).await;
                        return;
                    }
                    Ok(_) => {
                        self.fail_session_on_protocol_error(
                            session_id,
                            local_confirmed,
                            "Unexpected message during pairing".to_string(),
                        )
                        .await;
                        return;
                    }
                    Err(error) => {
                        self.fail_session_non_ban_classified(
                            session_id,
                            PairingFailure::from_protocol_error(error).with_context("Pairing connection failed: "),
                        ).await;
                        return;
                    }
                },
                _ = &mut timeout => {
                    self.expire_current_session(session_id).await;
                    return;
                }
            }

            if local_confirmed && remote_confirmed && !local_persisted {
                // Both users confirmed, but the peer has not been observed to
                // have persisted its own half. Write a *pending* note instead of
                // trust: if the link dies before the peer's acknowledgement
                // arrives, this side must not be left holding a durable record
                // for a device the other side never accepted (S3-P1-2).
                if let Err(error) = self
                    .record_pending_pairing(
                        session_id,
                        &hostname,
                        &remote_public_key,
                        &interface,
                        &address,
                    )
                    .await
                {
                    self.fail_session_non_ban_classified(session_id, PairingFailure::from(error))
                        .await;
                    return;
                }
                let Ok(frame) = Frame::try_new(Command::PairingPersisted, 0, 0, Vec::new()) else {
                    self.fail_session_non_ban_classified(
                        session_id,
                        PairingFailure::new(
                            PairingFailureKind::Unknown,
                            "Could not construct pairing completion",
                        ),
                    )
                    .await;
                    return;
                };
                if let Err(error) = connection.write_frame(&frame).await {
                    self.fail_session_non_ban_classified(
                        session_id,
                        PairingFailure::from_boxed(error)
                            .with_context("Could not confirm saved pairing: "),
                    )
                    .await;
                    return;
                }
                local_persisted = true;
            }

            if local_persisted && remote_persisted {
                // The peer has now told us it persisted its own half over this
                // authenticated session. Only here does the local record become
                // authoritative, so a one-sided active trust cannot outlive a
                // pairing that the other device never completed.
                if let Err(error) = self
                    .promote_pairing(
                        session_id,
                        &hostname,
                        &remote_public_key,
                        &interface,
                        &address,
                    )
                    .await
                {
                    self.fail_session_non_ban_classified(session_id, PairingFailure::from(error))
                        .await;
                    return;
                }
                if let Some(claim) = remote_invite.take() {
                    claim.commit();
                }
                match tokio::time::timeout(PAIRING_FINALIZE_TIMEOUT, connection.shutdown()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        log::warn!(
                            "Pairing transport close failed after local trust was committed: {error}"
                        );
                    }
                    Err(_) => {
                        log::warn!(
                            "Pairing transport close timed out after local trust was committed"
                        );
                    }
                }
                // Local trust and the terminal result were committed together.
                // Transport cleanup cannot change that result or revive a revoked session.
                return;
            }
        }
    }

    pub(super) async fn set_confirmation(&self, session_id: u64, local: bool, remote: bool) {
        let mut state = self.state.lock().await;
        if state.session_id != session_id {
            return;
        }
        if let Some(peer) = &mut state.peer {
            peer.local_confirmed = local;
            peer.remote_confirmed = remote;
        }
        state.phase = if local && !remote {
            PairingPhase::WaitingForPeer
        } else {
            PairingPhase::Verification
        };
    }

    /// Write the non-authoritative note that this side confirmed the pairing but
    /// has not yet seen the peer persist its own half. Nothing here grants
    /// access: while the note is the only record, `trusted_peer_keys` stays
    /// untouched, so admission, the connection pool, the peer directory and both
    /// UIs keep reporting the device as unpaired.
    pub(super) async fn record_pending_pairing(
        &self,
        session_id: u64,
        hostname: &str,
        remote_public_key: &[u8],
        interface: &str,
        address: &str,
    ) -> Result<(), PairingError> {
        self.record_pairing_intent(
            session_id,
            hostname,
            remote_public_key,
            interface,
            address,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn record_pairing_intent(
        &self,
        session_id: u64,
        hostname: &str,
        remote_public_key: &[u8],
        interface: &str,
        address: &str,
        commit_nonce: Option<[u8; 16]>,
    ) -> Result<(), PairingError> {
        // Keep the session alive until the note is durable. In particular,
        // revocation cannot return and then have this old session recreate it.
        let state = self.state.lock().await;
        if !state.enabled || state.session_id != session_id {
            return Err(PairingError::SessionClosed);
        }
        let settings = self.settings.lock().await;
        if !interface_allowed_in_mode(&settings.connection_mode, interface) {
            return Err(PairingError::ModeDisallowed);
        }
        settings
            .validate_pairing_key(hostname, &encode_public_key(remote_public_key))
            .map_err(|error| PairingError::Transport(error.to_string()))?;
        let record = PendingTrustRecord {
            hostname: hostname.to_string(),
            public_key: encode_public_key(remote_public_key),
            interface: interface.to_string(),
            address: address.to_string(),
            recorded_at: unix_now(),
            phase: PendingTrustPhase::Pending,
            commit_nonce,
        };
        let mut store = self.pending.lock().await;
        if store
            .get(hostname)
            .is_some_and(|known| known.public_key != record.public_key)
        {
            return Err(PairingError::Transport(
                "Pending pairing key changed; forget the previous device before pairing again"
                    .into(),
            ));
        }
        store
            .upsert(record)
            .map_err(|error| PairingError::Transport(format!("Could not record pairing: {error}")))
    }

    /// Make the pairing authoritative. Reached only after the peer sent
    /// `PairingPersisted` over the authenticated session. That proves the peer
    /// wrote its pending note, not that it has already promoted its active trust.
    /// The local durable commit and terminal state change together.
    ///
    /// The session state is held across the write on purpose. Releasing it
    /// between the check and the write leaves a window in which `cancel()` or
    /// `expire()` can finish — both take only the state lock — and the trust
    /// record would still be written for a session the user had just ended or
    /// that had timed out. Holding the guard makes the check and the write
    /// indivisible; the cost is that a status query waits for one settings
    /// write, which is the same wait the settings lock already imposed.
    async fn promote_pairing(
        &self,
        session_id: u64,
        hostname: &str,
        remote_public_key: &[u8],
        interface: &str,
        address: &str,
    ) -> Result<(), PairingError> {
        let mut state = self.state.lock().await;
        if !state.enabled || state.session_id != session_id {
            return Err(PairingError::SessionClosed);
        }
        #[cfg(test)]
        if let Some(gate) = self.promotion_gate.lock().await.clone() {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
        let public_key = encode_public_key(remote_public_key);
        let mut settings = self.settings.lock().await;
        if !interface_allowed_in_mode(&settings.connection_mode, interface) {
            return Err(PairingError::ModeDisallowed);
        }
        let result = if self.persist_trust {
            settings.trust_peer(hostname, &public_key, interface, Some(address))
        } else {
            settings.trust_peer_without_save(hostname, &public_key, interface, Some(address))
        };
        result.map_err(|error| {
            PairingError::Transport(format!("Could not save paired device: {error}"))
        })?;
        drop(settings);
        // The trust record is durable now; the note has served its purpose.
        // A failure to remove it is not fatal (the record is idempotent and
        // would be cleared by the next successful pairing), but it is worth
        // knowing about.
        let mut store = self.pending.lock().await;
        if let Err(error) = store.remove(hostname) {
            log::warn!("Could not clear the pending pairing record for {hostname}: {error}");
        }
        Self::commit_pairing_state(&mut state);
        self.window_signal.send_replace(false);
        if crate::diagnostics::is_collected() {
            crate::diagnostics::record(crate::diagnostics::Record {
                event: crate::diagnostics::Event::PairingConfirmed,
                peer: Some(hostname.to_string()),
                session: None,
                error: None,
            });
        }
        Ok(())
    }

    /// Pending records are exposed so a caller can tell the user which devices
    /// are half-paired, and so tests can assert that a failed pairing left a
    /// note rather than trust.
    pub async fn pending_trust(&self) -> Vec<PendingTrustRecord> {
        self.pending
            .lock()
            .await
            .records()
            .iter()
            .filter(|record| record.phase != PendingTrustPhase::Completed)
            .cloned()
            .collect()
    }

    /// Drop the note for a device the user has forgotten. Otherwise the half
    /// pairing of a device that was explicitly removed would linger on disk
    /// forever with nothing in the UI to explain it.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub async fn forget_pending(&self, hostname: &str) {
        let mut store = self.pending.lock().await;
        if let Err(error) = store.remove(hostname) {
            log::warn!("Could not clear the pending pairing record for {hostname}: {error}");
        }
    }

    /// Remove durable trust and close the current pairing window. A handshake
    /// installed after revocation is rejected until the user explicitly opens
    /// a new window. This also cancels pairing with a different peer.
    pub async fn revoke_peer(&self, hostname: &str) -> Result<(), PairingError> {
        // Same lock order as promotion: state -> settings -> pending.
        let mut state = self.state.lock().await;
        let control = state.control.take();
        state.enabled = false;
        state.phase = PairingPhase::Cancelled;
        state.peer = None;
        state.deadline = None;
        state.expires_at = None;
        state.error = None;
        state.failure_kind = None;
        state.generation = state.generation.wrapping_add(1);
        state.session_id = state.session_id.wrapping_add(1);
        state.session_direction = None;
        state.verification_deadline = None;
        state.manual = None;
        self.window_signal.send_replace(false);
        if let Some(control) = control {
            let _ = control.try_send(PairingAction::Cancel);
        }
        let mut settings = self.settings.lock().await;
        let mut store = self.pending.lock().await;
        store.retry_unavailable();
        if !store.is_writable()
            || store
                .get(hostname)
                .is_some_and(|record| record.commit_nonce.is_some())
        {
            // A retained proof-capable Pending note can otherwise recreate
            // trust after a supposedly successful forget. Fail closed by
            // disabling the peer, and report that forget needs a retry. Only
            // successful receipt invalidation may complete key removal.
            let cleanup = store.remove(hostname);
            let mut updated = settings.clone();
            if cleanup.is_err() {
                updated.enabled_peers.insert(hostname.to_string(), false);
            } else {
                updated.forget_peer_without_save(hostname);
            }
            if self.persist_trust {
                updated
                    .save()
                    .map_err(|error| PairingError::Transport(error.to_string()))?;
            }
            *settings = updated;
            if let Err(error) = cleanup {
                return Err(PairingError::Transport(format!("Could not discard pairing receipt; device disabled, retry forgetting after storage recovers: {error}")));
            }
            return Ok(());
        }
        drop(store);
        if self.persist_trust {
            settings
                .forget_peer(hostname)
                .map_err(|error| PairingError::Transport(error.to_string()))?;
        } else {
            settings.forget_peer_without_save(hostname);
        }
        // Trust removal is authoritative; a non-authoritative sidecar cleanup
        // failure must not report that forgetting the device failed.
        if let Err(error) = self.pending.lock().await.remove(hostname) {
            log::warn!("Trust revoked for {hostname}, but pending cleanup failed: {error}");
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn install_promotion_gate(&self, gate: Arc<PromotionGate>) {
        *self.promotion_gate.lock().await = Some(gate);
    }

    pub(super) fn commit_pairing_state(state: &mut PairingState) {
        state.enabled = false;
        state.phase = PairingPhase::Paired;
        state.deadline = None;
        state.expires_at = None;
        state.error = None;
        state.failure_kind = None;
        state.control = None;
        state.session_direction = None;
        state.verification_deadline = None;
        state.manual = None;
        state.generation = state.generation.wrapping_add(1);
    }

    /// Charged (lockout-counting) failure for one session, with its kind.
    pub(super) async fn fail_session_classified(&self, session_id: u64, failure: PairingFailure) {
        self.record_failure_for_session(
            Some(session_id),
            Some(failure.kind()),
            failure.into_message(),
        )
        .await;
    }

    /// Non-ban failure for one session, with its kind.
    pub(super) async fn fail_session_non_ban_classified(
        &self,
        session_id: u64,
        failure: PairingFailure,
    ) {
        self.record_non_ban_failure_for_session(
            Some(session_id),
            Some(failure.kind()),
            failure.into_message(),
        )
        .await;
    }

    /// Record a protocol anomaly from the peer. Before the local user confirms
    /// the verification code the peer is still anonymous, so an unexpected
    /// command only releases the slot. After local confirmation the session is
    /// attributed to a deliberate user action and the anomaly counts against
    /// the lockout budget.
    pub(super) async fn fail_session_on_protocol_error(
        &self,
        session_id: u64,
        local_confirmed: bool,
        error: String,
    ) {
        // A peer command/proof anomaly has no finer structural source than the
        // session state itself, so it stays coarse. Whether it charges the
        // lockout budget is unchanged.
        let failure = PairingFailure::new(PairingFailureKind::Unknown, error);
        if local_confirmed {
            self.fail_session_classified(session_id, failure).await;
        } else {
            self.fail_session_non_ban_classified(session_id, failure)
                .await;
        }
    }

    pub(super) async fn expire_current_session(self: &Arc<Self>, session_id: u64) {
        let (generation, session_timed_out) = {
            let state = self.state.lock().await;
            if state.session_id != session_id {
                return;
            }
            let window_deadline = state.deadline.unwrap_or_else(Instant::now);
            (
                state.generation,
                Instant::now() < window_deadline && state.control.is_some(),
            )
        };
        if session_timed_out {
            self.expire_session(session_id).await;
        } else {
            self.expire(generation).await;
        }
    }

    pub(super) async fn expire_session(&self, session_id: u64) {
        let control = {
            let mut state = self.state.lock().await;
            if !state.enabled || state.session_id != session_id || state.control.is_none() {
                return;
            }
            let owned_window_closed =
                self.release_manual_session_locked(&mut state, Some(session_id));
            let control = state.control.take();
            let message = "Pairing session timed out".to_string();
            state.peer = None;
            state.error = Some(message.clone());
            state.failure_kind = Some(PairingFailureKind::TimedOut);
            if crate::diagnostics::is_collected() {
                crate::diagnostics::record(crate::diagnostics::Record {
                    event: crate::diagnostics::Event::PairingFailed,
                    peer: None,
                    session: None,
                    error: crate::diagnostics::error_ref("PairingError::session_timeout", &message),
                });
            }
            state.phase = if owned_window_closed {
                PairingPhase::TimedOut
            } else {
                PairingPhase::Waiting
            };
            state.session_id = state.session_id.wrapping_add(1);
            state.session_direction = None;
            state.verification_deadline = None;
            control
        };
        if let Some(control) = control {
            let _ = control.send(PairingAction::Cancel).await;
        }
    }
}

pub(super) fn interface_allowed_in_mode(mode: &str, interface: &str) -> bool {
    let Some(mode) = crate::peer::types::ConnectionMode::parse(mode) else {
        return false;
    };
    let interface = match interface {
        "lan" => crate::peer::types::ConnectionInterface::Lan,
        "iroh" => crate::peer::types::ConnectionInterface::Iroh,
        "tailscale" => crate::peer::types::ConnectionInterface::Tailscale,
        _ => return false,
    };
    mode.allows(interface)
}

fn manual_cancelled() -> PairingFailure {
    PairingFailure::new(PairingFailureKind::Cancelled, "Pairing was cancelled")
}

fn manual_client_id(id: &str) -> Result<String, PairingFailure> {
    if id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
    {
        Ok(id.to_ascii_lowercase())
    } else {
        Err(PairingFailure::new(
            PairingFailureKind::InvalidArgument,
            "Invalid pairing attempt ID",
        ))
    }
}

fn unix_timestamp_after(duration: Duration) -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .saturating_add(duration)
        .as_secs()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn encode_public_key(public_key: &[u8]) -> String {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    STANDARD.encode(public_key)
}
