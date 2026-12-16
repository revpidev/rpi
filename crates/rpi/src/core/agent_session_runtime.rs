//! `AgentSessionRuntime` — owns the current [`AgentSession`] plus its
//! cwd-bound services, and performs session replacement
//! (new / fork / switch / import) with teardown + rebind.
//!
//! Port of `packages/coding-agent/src/core/agent-session-runtime.ts` @ pi
//! 0.82.1 (2efa728), updated to 4181f66 (v0.84.1+) for v0.11 T23 teardown
//! ordering (abort before `session_shutdown`, #7022).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use thiserror::Error;

use crate::core::agent_session::AgentSession;
use crate::core::agent_session_services::{AgentSessionRuntimeDiagnostic, AgentSessionServices};
use crate::core::extensions::{SessionShutdownReason, SessionStartEvent, SessionStartReason};
use crate::core::session_cwd::assert_session_cwd_exists;
use crate::core::session_manager::{NewSessionOptions, SessionManager};
use crate::error::RpiError;
use crate::tools::path_utils::resolve_path;

/// `CreateAgentSessionRuntimeResult` (agent-session-runtime.ts:23-26).
pub struct CreateAgentSessionRuntimeResult {
    pub session: AgentSession,
    pub services: AgentSessionServices,
    pub diagnostics: Vec<AgentSessionRuntimeDiagnostic>,
    pub model_fallback_message: Option<String>,
}

/// Options handed to the runtime factory
/// (`CreateAgentSessionRuntimeFactory` input, agent-session-runtime.ts:35-42).
pub struct CreateRuntimeOptions {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    pub session_manager: Arc<Mutex<SessionManager>>,
    pub session_start_event: Option<SessionStartEvent>,
    /// `projectTrustContext` (agent-session-runtime.ts:40): supplied by the
    /// interactive mode for session switches; `None` lets the factory build
    /// its own (main.ts:648-655).
    pub project_trust_context: Option<crate::core::trust_manager::ProjectTrustContext>,
}

/// `CreateAgentSessionRuntimeFactory` (agent-session-runtime.ts:35-42).
pub type CreateAgentSessionRuntimeFactory = Arc<
    dyn Fn(
            CreateRuntimeOptions,
        ) -> BoxFuture<'static, Result<CreateAgentSessionRuntimeResult, RpiError>>
        + Send
        + Sync,
>;

/// Thrown when import references a JSONL file path that does not exist
/// (`SessionImportFileNotFoundError`, agent-session-runtime.ts:46-54).
#[derive(Debug, Error)]
#[error("File not found: {}", .0.display())]
pub struct SessionImportFileNotFoundError(pub PathBuf);

/// `ReplacedSessionContext` (extensions/types.ts) — the session control
/// surface handed to `withSession` callbacks after a replacement.
pub struct ReplacedSessionContext {
    session: AgentSession,
}

impl ReplacedSessionContext {
    pub fn session(&self) -> &AgentSession {
        &self.session
    }

    pub async fn send_message(
        &self,
        custom_type: &str,
        content: Option<rpi_ai::types::UserContent>,
        display: bool,
        details: Option<serde_json::Value>,
        trigger_turn: Option<bool>,
        deliver_as: Option<crate::core::agent_session::CustomDeliverAs>,
    ) -> Result<(), RpiError> {
        self.session
            .send_custom_message(
                custom_type,
                content,
                display,
                details,
                trigger_turn,
                deliver_as,
            )
            .await
    }

    pub async fn send_user_message(
        &self,
        text: &str,
        images: Option<Vec<rpi_ai::types::ImageContent>>,
        deliver_as: Option<crate::core::extensions::StreamingBehavior>,
        expand_prompt_templates: Option<bool>,
    ) -> Result<(), RpiError> {
        self.session
            .send_user_message(text, images, deliver_as, expand_prompt_templates)
            .await
    }
}

/// Callbacks wired by the hosting mode (RPC/interactive).
pub type RebindSessionCallback = Box<dyn Fn(AgentSession) -> BoxFuture<'static, ()> + Send + Sync>;
pub type WithSessionCallback =
    Option<Box<dyn Fn(ReplacedSessionContext) -> BoxFuture<'static, ()> + Send + Sync>>;

/// `AgentSessionRuntime` (agent-session-runtime.ts:74-403).
pub struct AgentSessionRuntime {
    session: AgentSession,
    services: AgentSessionServices,
    create_runtime: CreateAgentSessionRuntimeFactory,
    diagnostics: Vec<AgentSessionRuntimeDiagnostic>,
    model_fallback_message: Option<String>,
    rebind_session: Option<RebindSessionCallback>,
    /// `reportedDiagnosticKeys` (agent-session-runtime.ts:82, 127-135 @
    /// fb0fe823): `(is error, message)` of every diagnostic
    /// [`Self::take_unreported_diagnostics`] returned so far.
    reported_diagnostic_keys: HashSet<(bool, String)>,
}

/// Setup callback for `new_session` (agent-session-runtime.ts:225).
pub type NewSessionSetup<'a> = Option<&'a (dyn Fn(&Mutex<SessionManager>) + Send + Sync)>;

/// `fork` / `clone` position (agent-session-runtime.ts:260).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForkPosition {
    Before,
    At,
}

pub struct ForkResult {
    pub cancelled: bool,
    pub selected_text: Option<String>,
}

impl AgentSessionRuntime {
    pub fn new(
        session: AgentSession,
        services: AgentSessionServices,
        create_runtime: CreateAgentSessionRuntimeFactory,
        diagnostics: Vec<AgentSessionRuntimeDiagnostic>,
        model_fallback_message: Option<String>,
    ) -> Self {
        let mut runtime = AgentSessionRuntime {
            session,
            services,
            create_runtime,
            diagnostics: Vec::new(),
            model_fallback_message,
            rebind_session: None,
            reported_diagnostic_keys: HashSet::new(),
        };
        runtime.diagnostics = runtime.fold_model_fallback(diagnostics);
        runtime
    }

    /// `main.ts:943-944 @ fb0fe823`: a model fallback while a model is
    /// selected is a warning like the others, so it reaches every mode at
    /// startup and after each replacement through
    /// [`Self::take_unreported_diagnostics`]; the "no model at all" case
    /// keeps the dedicated [`Self::model_fallback_message`] (each mode
    /// decides whether that is fatal).
    fn fold_model_fallback(
        &self,
        mut diagnostics: Vec<AgentSessionRuntimeDiagnostic>,
    ) -> Vec<AgentSessionRuntimeDiagnostic> {
        if let Some(message) = self.model_fallback_message.as_deref()
            && self.session.model().is_some()
        {
            diagnostics.push(AgentSessionRuntimeDiagnostic {
                level: crate::cli::diagnostics::DiagnosticLevel::Warning,
                message: message.to_owned(),
            });
        }
        diagnostics
    }

    pub fn services(&self) -> &AgentSessionServices {
        &self.services
    }

    pub fn session(&self) -> &AgentSession {
        &self.session
    }

    pub fn cwd(&self) -> &Path {
        &self.services.cwd
    }

    pub fn diagnostics(&self) -> &[AgentSessionRuntimeDiagnostic] {
        &self.diagnostics
    }

    /// `takeUnreportedDiagnostics()` (agent-session-runtime.ts:127-135 @
    /// fb0fe823): the current runtime's diagnostics that were not reported
    /// yet, marking them reported. The host calls this at startup and after
    /// each session replacement (/new, /resume, /fork, import), whose
    /// runtime collects its diagnostics again; a diagnostic with the same
    /// type and message as one returned before is left out, so an unchanged
    /// settings warning is not repeated on every replacement.
    pub fn take_unreported_diagnostics(&mut self) -> Vec<AgentSessionRuntimeDiagnostic> {
        let mut unreported = Vec::new();
        for diagnostic in &self.diagnostics {
            let key = (
                matches!(
                    diagnostic.level,
                    crate::cli::diagnostics::DiagnosticLevel::Error
                ),
                diagnostic.message.clone(),
            );
            if self.reported_diagnostic_keys.insert(key) {
                unreported.push(diagnostic.clone());
            }
        }
        unreported
    }

    pub fn model_fallback_message(&self) -> Option<&str> {
        self.model_fallback_message.as_deref()
    }

    /// `setRebindSession` (agent-session-runtime.ts:117-119).
    pub fn set_rebind_session(&mut self, rebind: Option<RebindSessionCallback>) {
        self.rebind_session = rebind;
    }

    async fn emit_before_switch(&self, reason: &str, target_session_file: Option<&str>) -> bool {
        let runner = self.session.extension_runner();
        if !runner.has_handlers("session_before_switch") {
            return false;
        }
        // Payload per agent-session-runtime.ts:140-145.
        runner
            .emit_cancelable_with(
                "session_before_switch",
                serde_json::json!({
                    "type": "session_before_switch",
                    "reason": reason,
                    "targetSessionFile": target_session_file,
                }),
            )
            .await
            .map(|result| result.cancel)
            .unwrap_or(false)
    }

    async fn emit_before_fork(&self, entry_id: &str, position: ForkPosition) -> bool {
        let runner = self.session.extension_runner();
        if !runner.has_handlers("session_before_fork") {
            return false;
        }
        // Payload per agent-session-runtime.ts:154-160.
        runner
            .emit_cancelable_with(
                "session_before_fork",
                serde_json::json!({
                    "type": "session_before_fork",
                    "entryId": entry_id,
                    "position": match position {
                        ForkPosition::Before => "before",
                        ForkPosition::At => "at",
                    },
                }),
            )
            .await
            .map(|result| result.cancel)
            .unwrap_or(false)
    }

    /// `teardownCurrent` (agent-session-runtime.ts:167-178).
    ///
    /// Settle any active response first so the aborted turn (including tool
    /// results) is persisted to the outgoing session before it is replaced
    /// (#7022, R3.4.9). Upstream order: `await session.abort()` → emit
    /// `session_shutdown` → `beforeSessionInvalidate` → `session.dispose()`.
    async fn teardown_current(&self, reason: SessionShutdownReason, target: Option<String>) {
        // #7022: settle the active turn so tool results land in the outgoing
        // session file before shutdown listeners observe the replacement.
        self.session.abort().await;
        if self
            .session
            .extension_runner()
            .has_handlers("session_shutdown")
        {
            self.session
                .extension_runner()
                .emit_event(
                    "session_shutdown",
                    serde_json::json!({
                        "type": "session_shutdown",
                        "reason": reason.as_str(),
                        "targetSessionFile": target,
                    }),
                )
                .await;
        }
        self.session.dispose();
    }

    fn apply(&mut self, result: CreateAgentSessionRuntimeResult) {
        self.session = result.session;
        self.services = result.services;
        self.model_fallback_message = result.model_fallback_message;
        self.diagnostics = self.fold_model_fallback(result.diagnostics);
    }

    /// `finishSessionReplacement` (agent-session-runtime.ts:184-191).
    async fn finish_session_replacement(&self, with_session: WithSessionCallback) {
        if let Some(rebind) = &self.rebind_session {
            rebind(self.session.clone()).await;
        }
        if let Some(with_session) = with_session {
            with_session(ReplacedSessionContext {
                session: self.session.clone(),
            })
            .await;
        }
    }

    /// `switchSession` (agent-session-runtime.ts:193-221).
    /// `project_trust_context_factory` (interactive-mode.ts:4816/4830):
    /// builds the trust prompt context for the target cwd (T15 W7); called
    /// only when the target session lives in another cwd.
    pub async fn switch_session(
        &mut self,
        session_path: &str,
        cwd_override: Option<&str>,
        with_session: WithSessionCallback,
        project_trust_context_factory: Option<
            crate::core::trust_manager::ProjectTrustContextFactory,
        >,
    ) -> Result<bool, RpiError> {
        if self.emit_before_switch("resume", Some(session_path)).await {
            return Ok(true);
        }

        let previous_session_file = self.session.session_file();
        let custom_session_dir = {
            let manager = self.session.session_manager();
            let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
            manager.get_custom_session_dir().map(Path::to_path_buf)
        };
        let session_manager = SessionManager::open(
            Path::new(session_path),
            custom_session_dir.as_deref(),
            cwd_override.map(Path::new),
        )?;
        assert_session_cwd_exists(&session_manager, self.cwd()).map_err(RpiError::from)?;
        let target_file = session_manager
            .get_session_file()
            .map(|p| p.to_string_lossy().into_owned());
        let new_cwd = session_manager.get_cwd().to_path_buf();
        let session_manager = Arc::new(Mutex::new(session_manager));

        self.teardown_current(SessionShutdownReason::Resume, target_file)
            .await;
        self.apply(
            (self.create_runtime)(CreateRuntimeOptions {
                cwd: new_cwd.clone(),
                agent_dir: self.services.agent_dir.clone(),
                session_manager,
                session_start_event: Some(SessionStartEvent {
                    reason: SessionStartReason::Resume,
                    previous_session_file: previous_session_file
                        .map(|p| p.to_string_lossy().into_owned()),
                }),
                project_trust_context: project_trust_context_factory
                    .filter(|_| new_cwd != *self.cwd())
                    .map(|factory| factory(&new_cwd)),
            })
            .await?,
        );
        self.finish_session_replacement(with_session).await;
        Ok(false)
    }

    /// `newSession` (agent-session-runtime.ts:223-257).
    pub async fn new_session(
        &mut self,
        parent_session: Option<&str>,
        setup: NewSessionSetup<'_>,
        with_session: WithSessionCallback,
    ) -> Result<bool, RpiError> {
        if self.emit_before_switch("new", None).await {
            return Ok(true);
        }

        let previous_session_file = self.session.session_file();
        let (custom_session_dir, is_persisted) = {
            let manager = self.session.session_manager();
            let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
            (
                manager.get_custom_session_dir().map(Path::to_path_buf),
                manager.is_persisted(),
            )
        };
        let mut session_manager = if is_persisted {
            SessionManager::create(
                self.cwd(),
                custom_session_dir.as_deref(),
                NewSessionOptions::default(),
            )?
        } else {
            SessionManager::in_memory(Some(self.cwd()), NewSessionOptions::default())?
        };
        if let Some(parent_session) = parent_session {
            session_manager.new_session(NewSessionOptions {
                id: None,
                parent_session: Some(parent_session.to_owned()),
            })?;
        }
        let target_file = session_manager
            .get_session_file()
            .map(|p| p.to_string_lossy().into_owned());
        let session_manager = Arc::new(Mutex::new(session_manager));

        self.teardown_current(SessionShutdownReason::New, target_file)
            .await;
        self.apply(
            (self.create_runtime)(CreateRuntimeOptions {
                cwd: self.services.cwd.clone(),
                agent_dir: self.services.agent_dir.clone(),
                session_manager: session_manager.clone(),
                session_start_event: Some(SessionStartEvent {
                    reason: SessionStartReason::New,
                    previous_session_file: previous_session_file
                        .map(|p| p.to_string_lossy().into_owned()),
                }),
                project_trust_context: None,
            })
            .await?,
        );
        if let Some(setup) = setup {
            setup(&session_manager);
            let messages = session_manager
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .build_session_context()
                .messages;
            self.session.agent().set_messages(messages);
        }
        self.finish_session_replacement(with_session).await;
        Ok(false)
    }

    /// `fork` (agent-session-runtime.ts:259-349).
    pub async fn fork(
        &mut self,
        entry_id: &str,
        position: ForkPosition,
        with_session: WithSessionCallback,
    ) -> Result<ForkResult, RpiError> {
        if self.emit_before_fork(entry_id, position).await {
            return Ok(ForkResult {
                cancelled: true,
                selected_text: None,
            });
        }

        let selected_entry = {
            let manager = self.session.session_manager();
            let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
            manager.get_entry(entry_id)
        };
        let Some(selected_entry) = selected_entry else {
            return Err(RpiError::Session("Invalid entry ID for forking".to_owned()));
        };

        let mut selected_text: Option<String> = None;
        let target_leaf_id: Option<String> = match position {
            ForkPosition::At => Some(selected_entry.id().to_owned()),
            ForkPosition::Before => {
                let known = selected_entry.known();
                let is_user_message = matches!(
                    known,
                    Some(rpi_agent::session::SessionEntry::Message(entry))
                        if matches!(entry.message, rpi_agent::AgentMessage::User(_))
                );
                if !is_user_message {
                    return Err(RpiError::Session("Invalid entry ID for forking".to_owned()));
                }
                if let Some(rpi_agent::session::SessionEntry::Message(entry)) = known
                    && let rpi_agent::AgentMessage::User(user) = &entry.message
                {
                    selected_text = Some(rpi_ai::utils::text::content_text_user(&user.content, ""));
                }
                selected_entry.parent_id().map(str::to_owned)
            }
        };

        let previous_session_file = self.session.session_file();
        let is_persisted = {
            let manager = self.session.session_manager();
            let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
            manager.is_persisted()
        };

        if is_persisted {
            let current_session_file = self.session.session_file().ok_or_else(|| {
                RpiError::Session("Persisted session is missing a session file".to_owned())
            })?;
            let custom_session_dir = {
                let manager = self.session.session_manager();
                let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
                manager.get_custom_session_dir().map(Path::to_path_buf)
            };

            let Some(target_leaf_id) = target_leaf_id else {
                // No target leaf: new empty session parented at the current
                // file (agent-session-runtime.ts:293-307).
                let mut session_manager = SessionManager::create(
                    self.cwd(),
                    custom_session_dir.as_deref(),
                    NewSessionOptions::default(),
                )?;
                session_manager.new_session(NewSessionOptions {
                    id: None,
                    parent_session: Some(current_session_file.to_string_lossy().into_owned()),
                })?;
                let target_file = session_manager
                    .get_session_file()
                    .map(|p| p.to_string_lossy().into_owned());
                self.teardown_current(SessionShutdownReason::Fork, target_file)
                    .await;
                self.apply(
                    (self.create_runtime)(CreateRuntimeOptions {
                        cwd: self.services.cwd.clone(),
                        agent_dir: self.services.agent_dir.clone(),
                        session_manager: Arc::new(Mutex::new(session_manager)),
                        session_start_event: Some(SessionStartEvent {
                            reason: SessionStartReason::Fork,
                            previous_session_file: previous_session_file
                                .map(|p| p.to_string_lossy().into_owned()),
                        }),
                        project_trust_context: None,
                    })
                    .await?,
                );
                self.finish_session_replacement(with_session).await;
                return Ok(ForkResult {
                    cancelled: false,
                    selected_text,
                });
            };

            if !current_session_file.exists() {
                return Err(RpiError::Session(
                    "This session has not been saved yet. Send a message before cloning or forking it."
                        .to_owned(),
                ));
            }
            // Keep the cwd the session runs in; it differs from the header's
            // after "continue in current cwd" (agent-session-runtime.ts:318-320).
            let mut session_manager = SessionManager::open(
                &current_session_file,
                custom_session_dir.as_deref(),
                Some(self.cwd()),
            )?;
            let forked_path = session_manager.create_branched_session(&target_leaf_id)?;
            let Some(_forked_path) = forked_path else {
                return Err(RpiError::Session(
                    "Failed to create forked session".to_owned(),
                ));
            };
            let new_cwd = session_manager.get_cwd().to_path_buf();
            let target_file = session_manager
                .get_session_file()
                .map(|p| p.to_string_lossy().into_owned());
            self.teardown_current(SessionShutdownReason::Fork, target_file)
                .await;
            self.apply(
                (self.create_runtime)(CreateRuntimeOptions {
                    cwd: new_cwd,
                    agent_dir: self.services.agent_dir.clone(),
                    session_manager: Arc::new(Mutex::new(session_manager)),
                    session_start_event: Some(SessionStartEvent {
                        reason: SessionStartReason::Fork,
                        previous_session_file: previous_session_file
                            .clone()
                            .map(|p| p.to_string_lossy().into_owned()),
                    }),
                    project_trust_context: None,
                })
                .await?,
            );
            self.finish_session_replacement(with_session).await;
            return Ok(ForkResult {
                cancelled: false,
                selected_text,
            });
        }

        // In-memory session (agent-session-runtime.ts:332-348 @ 9841914).
        // Tear down FIRST so an in-flight turn settles before the fork
        // rewrites the shared session (56c6fb33c, #8724/#8937): the aborted
        // turn's tail events and persistence complete against the OLD
        // session state, then the branch happens.
        let session_manager = self.session.session_manager();
        {
            let target_file = {
                let manager = session_manager.lock().unwrap_or_else(|e| e.into_inner());
                manager
                    .get_session_file()
                    .map(|p| p.to_string_lossy().into_owned())
            };
            self.teardown_current(SessionShutdownReason::Fork, target_file)
                .await;
            let mut manager = session_manager.lock().unwrap_or_else(|e| e.into_inner());
            match &target_leaf_id {
                None => {
                    // Empty fork: `parentSession` uses the pre-fork capture
                    // (agent-session-runtime.ts:338-341 @ 56c6fb33c).
                    manager.new_session(NewSessionOptions {
                        id: None,
                        parent_session: previous_session_file
                            .clone()
                            .map(|p| p.to_string_lossy().into_owned()),
                    })?;
                }
                Some(target_leaf_id) => {
                    manager.create_branched_session(target_leaf_id)?;
                }
            }
        }
        self.apply(
            (self.create_runtime)(CreateRuntimeOptions {
                cwd: self.services.cwd.clone(),
                agent_dir: self.services.agent_dir.clone(),
                session_manager,
                session_start_event: Some(SessionStartEvent {
                    reason: SessionStartReason::Fork,
                    previous_session_file: previous_session_file
                        .clone()
                        .map(|p| p.to_string_lossy().into_owned()),
                }),
                project_trust_context: None,
            })
            .await?,
        );
        self.finish_session_replacement(with_session).await;
        Ok(ForkResult {
            cancelled: false,
            selected_text,
        })
    }

    /// `importFromJsonl` (agent-session-runtime.ts:358-393).
    pub async fn import_from_jsonl(
        &mut self,
        input_path: &str,
        cwd_override: Option<&str>,
    ) -> Result<bool, RpiError> {
        let resolved_path = resolve_path(
            input_path,
            &std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
        );
        if !resolved_path.exists() {
            return Err(SessionImportFileNotFoundError(resolved_path).into());
        }

        let session_dir = {
            let manager = self.session.session_manager();
            let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
            manager.get_session_dir().to_path_buf()
        };
        if !session_dir.exists() {
            std::fs::create_dir_all(&session_dir)?;
        }

        let (destination_path, source_already_stored) =
            probe_import_destination(&session_dir, &resolved_path);
        if self
            .emit_before_switch("resume", Some(&destination_path.to_string_lossy()))
            .await
        {
            return Ok(true);
        }

        let previous_session_file = self.session.session_file();
        if !source_already_stored {
            // `COPYFILE_EXCL` equivalent (agent-session-runtime.ts:386-388):
            // exclusive create -- a concurrent import landing the same name
            // fails here instead of overwriting.
            copy_exclusive(&resolved_path, &destination_path)?;
        }

        let custom_session_dir = {
            let manager = self.session.session_manager();
            let manager = manager.lock().unwrap_or_else(|e| e.into_inner());
            manager.get_custom_session_dir().map(Path::to_path_buf)
        };
        let session_manager = {
            let session_manager = SessionManager::open(
                &destination_path,
                custom_session_dir.as_deref(),
                cwd_override.map(Path::new),
            )?;
            // Keep the typed `MissingSessionCwdError` for `/import`'s
            // prompt/recovery arm (V17-08 #63; interactive-mode.ts:6589-6600).
            // The import did not happen; drop the copy so a retry with a cwd
            // override or a fork leaves no stray file (agent-session-runtime.ts:390-396).
            if let Err(error) = assert_session_cwd_exists(&session_manager, self.cwd()) {
                if !source_already_stored {
                    let _ = std::fs::remove_file(&destination_path);
                }
                return Err(error.into());
            }
            session_manager
        };
        let new_cwd = session_manager.get_cwd().to_path_buf();
        let target_file = session_manager
            .get_session_file()
            .map(|p| p.to_string_lossy().into_owned());

        self.teardown_current(SessionShutdownReason::Resume, target_file)
            .await;
        self.apply(
            (self.create_runtime)(CreateRuntimeOptions {
                cwd: new_cwd,
                agent_dir: self.services.agent_dir.clone(),
                session_manager: Arc::new(Mutex::new(session_manager)),
                session_start_event: Some(SessionStartEvent {
                    reason: SessionStartReason::Resume,
                    previous_session_file: previous_session_file
                        .map(|p| p.to_string_lossy().into_owned()),
                }),
                project_trust_context: None,
            })
            .await?,
        );
        self.finish_session_replacement(None).await;
        Ok(false)
    }

    /// `dispose` (agent-session-runtime.ts:395-402), including the #11692
    /// credential-write drain before process exit.
    pub async fn dispose(&self) {
        // Settle the active turn before extensions observe `session_shutdown`
        // (agent-session-runtime.ts:417-423).
        self.session.abort().await;
        self.session
            .extension_runner()
            .emit("session_shutdown")
            .await;
        self.session.dispose();
        self.services.model_runtime.settle_credential_writes().await;
    }
}

/// `createAgentSessionRuntime` (agent-session-runtime.ts:411-429).
pub async fn create_agent_session_runtime(
    create_runtime: CreateAgentSessionRuntimeFactory,
    options: CreateRuntimeOptions,
) -> Result<AgentSessionRuntime, RpiError> {
    {
        let manager = options
            .session_manager
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert_session_cwd_exists(&manager, &options.cwd)
            .map_err(|error| RpiError::Session(error.to_string()))?;
    }
    let result = (create_runtime)(options).await?;
    Ok(AgentSessionRuntime::new(
        result.session,
        result.services,
        create_runtime,
        result.diagnostics,
        result.model_fallback_message,
    ))
}

/// Destination probe for `importFromJsonl` (agent-session-runtime.ts:369-379
/// @ 9841914, 1a773c8e7 #8985): `<name>-1.ext`, `-2`, ... while the target
/// exists -- never overwrite an existing session. Returns the probed
/// destination plus whether the source already sits there (copy skipped).
fn probe_import_destination(
    session_dir: &std::path::Path,
    resolved_path: &std::path::Path,
) -> (PathBuf, bool) {
    let mut destination_path = session_dir.join(resolved_path.file_name().unwrap_or_default());
    let source_already_stored = resolve_path(
        &destination_path.to_string_lossy(),
        &std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
    ) == resolved_path;
    if !source_already_stored {
        let stem = destination_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let extension = destination_path
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy()))
            .unwrap_or_default();
        let mut suffix = 1;
        while destination_path.exists() {
            destination_path =
                session_dir.join(format!("{stem}-{suffix}{extension}", suffix = suffix));
            suffix += 1;
        }
    }
    (destination_path, source_already_stored)
}

/// `copyFileSync(src, dest, COPYFILE_EXCL)` equivalent
/// (agent-session-runtime.ts:386-388): exclusive create -- fails when the
/// destination already exists, never truncates an existing session.
fn copy_exclusive(source: &std::path::Path, destination: &std::path::Path) -> Result<(), RpiError> {
    use std::io::{Read, Write};
    let mut source_file = std::fs::File::open(source)?;
    let mut destination_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)?;
    let mut buffer = Vec::new();
    source_file.read_to_end(&mut buffer)?;
    destination_file.write_all(&buffer)?;
    Ok(())
}

#[cfg(test)]
mod v14_02_tests {
    use super::*;

    /// FR-C (1a773c8e7, #8985): same-name imports probe `-1`, `-2` ... free
    /// slots instead of overwriting.
    #[test]
    fn import_destination_probe_appends_suffixes_for_collisions() {
        let tmp = std::env::temp_dir().join(format!(
            "rpi-probe-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&tmp).expect("dir");
        // Imports arrive from outside the session directory.
        let outside = tmp.join("outside");
        std::fs::create_dir_all(&outside).expect("outside dir");
        let source = outside.join("source.jsonl");
        std::fs::write(&source, "x").expect("write source");

        // Empty destination dir: no suffix (source passed in already
        // resolved, like import_from_jsonl).
        let resolved = resolve_path(&source.to_string_lossy(), &PathBuf::from("/"));
        let (dest, already) = probe_import_destination(&tmp, &resolved);
        assert_eq!(dest, tmp.join("source.jsonl"));
        assert!(!already);

        // One collision: -1.
        std::fs::write(tmp.join("source.jsonl"), "existing").expect("write");
        let (dest, already) = probe_import_destination(&tmp, &resolved);
        assert_eq!(dest, tmp.join("source-1.jsonl"));
        assert!(!already);

        // Two collisions: -2.
        std::fs::write(tmp.join("source-1.jsonl"), "existing").expect("write");
        let (dest, _) = probe_import_destination(&tmp, &resolved);
        assert_eq!(dest, tmp.join("source-2.jsonl"));

        // Source already stored: identity, copy skipped.
        let stored = tmp.join("source-1.jsonl");
        let resolved = resolve_path(&stored.to_string_lossy(), &PathBuf::from("/"));
        let (dest, already) = probe_import_destination(&tmp, &resolved);
        assert_eq!(dest, stored);
        assert!(already);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// FR-C R2: the copy is exclusive-create — an existing destination
    /// fails instead of being overwritten (COPYFILE_EXCL semantics).
    #[test]
    fn copy_exclusive_never_overwrites() {
        let tmp = std::env::temp_dir().join(format!(
            "rpi-copy-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&tmp).expect("dir");
        let source = tmp.join("src.jsonl");
        std::fs::write(&source, "session-content").expect("write source");
        let dest = tmp.join("dest.jsonl");

        copy_exclusive(&source, &dest).expect("first copy succeeds");
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "session-content");

        std::fs::write(&source, "new-content").expect("rewrite source");
        let error = copy_exclusive(&source, &dest).expect_err("second copy must fail");
        assert!(matches!(error, RpiError::Io(_)), "{error:?}");
        // The existing destination was NOT truncated/overwritten.
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "session-content");

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
