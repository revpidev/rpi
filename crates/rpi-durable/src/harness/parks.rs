//! Tool parks: how the Harness tells `execute()`'s park from a result, why a
//! park breaks its shape, and how it tells a base tool's parks from a
//! wrapper's (port of `packages/durable/src/harness/parks.ts` @ fb0fe823).
//!
//! Rust shape note: upstream carries the base's parks on the api object under
//! an own symbol property (`BASE_PARKS`), which a wrapper spreads on to its
//! base; the port keeps them in an [`ToolExecutionApi::base_parks`] cell the
//! api hands out, and identifies composites by wrapping their `execute` in a
//! marker type instead of a `WeakSet`.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::chord::context::Context;
use crate::chord::json::JsonObject;

use crate::harness::types::{
    ToolExecute, ToolExecuteError, ToolExecutionApi, ToolExecutionResult, ToolPark,
    ToolRegistration, ToolReturned,
};
#[allow(unused_imports)]
use ToolExecutionResult as _KeepResult;

/// Whether `execute()` returned a park rather than a result (upstream `isPark`).
pub fn is_park(returned: &ToolReturned) -> bool {
    returned.is_park()
}

/// The parks a wrapped base returned in one run of a tool, as the run's api
/// carries them (upstream `ParkCarrier`).
pub type ParkCarrier = Arc<Mutex<Vec<ToolPark>>>;

/// Why a park breaks its shape (spec suspendable §4.1), or `None`: kind
/// `sleep` or `wait` and no result field — both hold for every Rust
/// [`ToolPark`], where upstream inspects the object — and, when `tool` is a
/// wrapper's composite (§9), one its base returned in this run, whose api is
/// `api`. Rules on what it waits for are the commit's.
pub fn park_error(
    tool: &ToolRegistration,
    park: &ToolPark,
    api: &dyn ToolExecutionApi,
) -> Option<String> {
    if is_composite(tool) {
        let carried = api.base_parks();
        let returned_by_base = carried.as_ref().is_some_and(|carried| {
            carried
                .lock()
                .map(|carried| carried.iter().any(|each| each == park))
                .unwrap_or(false)
        });
        if !returned_by_base {
            return Some("a wrapper returned a park its base did not return".to_string());
        }
    }
    None
}

/// The `execute` of a wrapper's composite: the marker the Harness identifies
/// composites by.
struct CompositeExecute {
    inner: Arc<dyn ToolExecute>,
}

#[async_trait]
impl ToolExecute for CompositeExecute {
    async fn execute(
        &self,
        args: JsonObject,
        api: &dyn ToolExecutionApi,
        context: &Context,
    ) -> Result<ToolReturned, ToolExecuteError> {
        self.inner.execute(args, api, context).await
    }

    async fn execute_result(
        &self,
        _args: JsonObject,
        _api: &dyn ToolExecutionApi,
        _context: &Context,
    ) -> Result<ToolExecutionResult, ToolExecuteError> {
        Err("a composite runs through execute()".into())
    }

    fn has_cancel(&self) -> bool {
        self.inner.has_cancel()
    }

    async fn cancel(
        &self,
        args: JsonObject,
        api: &dyn ToolExecutionApi,
        context: &Context,
    ) -> Result<(), ToolExecuteError> {
        self.inner.cancel(args, api, context).await
    }
}

/// Whether `wrap` built `tool` as a composite over a base.
pub fn is_composite(tool: &ToolRegistration) -> bool {
    // Trait-object upcast to `dyn Any` (the trait's `Any` supertrait).
    let any: &dyn std::any::Any = tool.execute.as_ref();
    any.is::<CompositeExecute>()
}

/// The `execute` of a base a wrapper wraps for the first time: records every
/// park it returns in its run's api, so the composite's own parks are told
/// apart.
struct BaseRecordingExecute {
    inner: Arc<dyn ToolExecute>,
}

#[async_trait]
impl ToolExecute for BaseRecordingExecute {
    async fn execute(
        &self,
        args: JsonObject,
        api: &dyn ToolExecutionApi,
        context: &Context,
    ) -> Result<ToolReturned, ToolExecuteError> {
        let returned = self.inner.execute(args, api, context).await?;
        if let ToolReturned::Park(park) = &returned
            && let Some(carried) = api.base_parks()
            && let Ok(mut carried) = carried.lock()
        {
            carried.push(park.clone());
        }
        Ok(returned)
    }

    async fn execute_result(
        &self,
        _args: JsonObject,
        _api: &dyn ToolExecutionApi,
        _context: &Context,
    ) -> Result<ToolExecutionResult, ToolExecuteError> {
        Err("a wrapped base runs through execute()".into())
    }

    fn has_cancel(&self) -> bool {
        self.inner.has_cancel()
    }

    async fn cancel(
        &self,
        args: JsonObject,
        api: &dyn ToolExecutionApi,
        context: &Context,
    ) -> Result<(), ToolExecuteError> {
        self.inner.cancel(args, api, context).await
    }
}

/// Apply `wrap` to `tool` as tool wrappers apply (spec suspendable §9): the
/// first wrapper of a base gets a copy whose `execute()` records every park it
/// returns in its run's api, so the composite's own parks are told apart. A
/// wrapper never parks: one passes `api` to its base unchanged and returns
/// the base's park unchanged; a park of its own ends the call `invalid_park`.
pub fn wrap_composite(
    tool: &ToolRegistration,
    wrap: &Arc<dyn Fn(ToolRegistration) -> ToolRegistration + Send + Sync>,
) -> ToolRegistration {
    let base = if is_composite(tool) {
        tool.clone()
    } else {
        tool.with_execute(Arc::new(BaseRecordingExecute {
            inner: Arc::clone(&tool.execute),
        }))
    };
    let composite = wrap(base);
    composite.with_execute(Arc::new(CompositeExecute {
        inner: Arc::clone(&composite.execute),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chord::json::JsonValue;
    use crate::harness::types::ToolReplay;
    use rpi_ai::types::Tool as AiTool;

    fn tool(name: &str, execute: Arc<dyn ToolExecute>) -> ToolRegistration {
        ToolRegistration {
            tool: AiTool {
                name: name.to_string(),
                description: name.to_string(),
                parameters: serde_json::json!({ "type": "object", "properties": {} }),
                constrained_sampling: None,
            },
            namespace: None,
            replay: ToolReplay::Unsafe,
            execution_mode: None,
            prepare_arguments: None,
            output_limits: None,
            structured_output_schema: None,
            callers: None,
            deferred: false,
            execute,
        }
    }

    struct ParkOnce;

    #[async_trait]
    impl ToolExecute for ParkOnce {
        async fn execute(
            &self,
            _args: JsonObject,
            _api: &dyn ToolExecutionApi,
            _context: &Context,
        ) -> Result<ToolReturned, ToolExecuteError> {
            Ok(ToolReturned::Park(ToolPark::Sleep {
                checkpoint: None,
                until: None,
                signals: Some(vec![crate::signals::SignalKey::new("test.done", "k")]),
            }))
        }
    }

    struct Api {
        parks: ParkCarrier,
    }

    #[async_trait]
    impl ToolExecutionApi for Api {
        fn task_id(&self) -> crate::ids::TaskId {
            crate::ids::id_from_number(1)
        }
        fn conversation_id(&self) -> crate::ids::ConversationId {
            crate::ids::id_from_number(1)
        }
        fn call_id(&self) -> &str {
            "c1"
        }
        fn base_parks(&self) -> Option<ParkCarrier> {
            Some(Arc::clone(&self.parks))
        }
        fn registry(&self) -> std::sync::Arc<dyn crate::harness::types::RegistrySnapshot> {
            unimplemented!()
        }
        async fn agent(
            &self,
            _context: &Context,
        ) -> Result<crate::harness::types::Agent, crate::session::SessionError> {
            unimplemented!()
        }
        fn models(&self) -> rpi_ai::models::Models {
            unimplemented!()
        }
        fn env(&self) -> Option<std::sync::Arc<dyn crate::harness::types::ExecutionEnv>> {
            None
        }
        fn now(&self) -> Result<f64, crate::session::SessionError> {
            Ok(0.0)
        }
        fn output(
            &self,
            _chunk: &[u8],
            _skipped: Option<crate::harness::types::OutputSkip>,
        ) -> Result<(), String> {
            Ok(())
        }
        fn output_window(&self) -> Option<crate::harness::types::OutputWindow> {
            None
        }
        fn retained_output(&self) -> Result<crate::harness::types::RetainedOutput, String> {
            Ok(Default::default())
        }
        fn diagnostic(&self, _diagnostic: crate::harness::types::ToolDiagnostic) {}
        async fn details(
            &self,
            _value: JsonValue,
            _context: &Context,
        ) -> Result<(), crate::session::SessionError> {
            Ok(())
        }
        async fn commit(
            &self,
            _change: crate::harness::types::ToolCommitFn,
            _context: &Context,
        ) -> Result<JsonValue, crate::session::SessionError> {
            Ok(JsonValue::Null)
        }
        async fn memo(
            &self,
            _name: &str,
            _context: &Context,
        ) -> Result<Option<JsonValue>, crate::session::SessionError> {
            Ok(None)
        }
        async fn memo_set(
            &self,
            _name: &str,
            _value: JsonValue,
            _context: &Context,
        ) -> Result<JsonValue, crate::session::SessionError> {
            Ok(_value)
        }
        async fn create_task(
            &self,
            _definition: crate::harness::types::AnyTask,
            _input: JsonValue,
            _ownership: crate::session::TaskOwnership,
            _background: bool,
            _abandon_on_restart: Option<bool>,
            _key: Option<String>,
            _context: &Context,
        ) -> Result<crate::ids::TaskId, crate::session::SessionError> {
            unimplemented!()
        }
        async fn get_task(
            &self,
            _id: crate::ids::TaskId,
            _context: &Context,
        ) -> Result<Option<crate::types::TaskRecord>, crate::session::SessionError> {
            Ok(None)
        }
        async fn wait_for_task(
            &self,
            _id: crate::ids::TaskId,
            _context: &Context,
        ) -> Result<crate::harness::types::SettledTask<JsonValue>, crate::session::SessionError>
        {
            unimplemented!()
        }
        async fn conversation(
            &self,
            _id: crate::ids::ConversationId,
            _context: &Context,
        ) -> Result<
            Option<std::sync::Arc<dyn crate::harness::types::ConversationHandle>>,
            crate::session::SessionError,
        > {
            Ok(None)
        }
        async fn execute_tool(
            &self,
            _name: &str,
            _args: JsonObject,
            _context: &Context,
            _options: crate::harness::types::NestedCallOptions,
        ) -> Result<crate::harness::types::NestedToolExecutionResult, crate::session::SessionError>
        {
            unimplemented!()
        }
    }

    #[tokio::test]
    async fn a_wrapper_may_only_return_its_bases_park() {
        let base = tool("base", Arc::new(ParkOnce));
        assert!(!is_composite(&base));
        // The wrapped base records its park in the api's carrier.
        let parks: ParkCarrier = Arc::new(Mutex::new(Vec::new()));
        let api = Api {
            parks: Arc::clone(&parks),
        };
        let wrapped_base = wrap_composite(
            &base,
            &(Arc::new(|tool: ToolRegistration| tool)
                as Arc<dyn Fn(ToolRegistration) -> ToolRegistration + Send + Sync>),
        );
        assert!(is_composite(&wrapped_base));
        // The composite passes the base's park through unchanged: the harness
        // sees the base's recorded park and accepts it.
        let returned = wrapped_base
            .execute
            .execute(
                JsonObject::new(),
                &api,
                &crate::chord::context::BACKGROUND_CONTEXT,
            )
            .await
            .unwrap();
        let park = match &returned {
            ToolReturned::Park(park) => park.clone(),
            ToolReturned::Result(_) => panic!("park"),
        };
        assert_eq!(parks.lock().unwrap().len(), 1);
        assert_eq!(park_error(&wrapped_base, &park, &api), None);
        // A park of the composite's own is refused.
        let own = ToolPark::Wait {
            checkpoint: None,
            on: Vec::new(),
            policy: crate::types::JoinPolicy::AllSettled,
        };
        assert_eq!(
            park_error(&wrapped_base, &own, &api).as_deref(),
            Some("a wrapper returned a park its base did not return")
        );
        // A base's park is never checked.
        assert_eq!(park_error(&base, &own, &api), None);
    }
}
