//! Operator-disabled feature groups of the parent-facing `subagent` tool
//! (V110-04 R110-S20, upstream v0.90.0 #3323).
//!
//! Port of `src/shared/disabled-features.ts` @ f8248a7d (pi-subagents
//! v0.90.0): `config.disabledFeatures` names feature groups an operator can
//! remove from the tool. Each group owns the parameters and actions that
//! enabled features do not need, so hiding a group cannot remove a field that
//! enabled behavior still needs. The schema drops the group's parameters and
//! a request that uses one is rejected with the upstream wording.
//!
//! Intentional differences: rpi has no Gist session sharing, no schedules,
//! no Herdr/Rex panes, no watchdog and no JavaScript workflow scripts
//! ([N/A]/[DEFER]/[N/A-struct] in the v0.1.10 extension requirements), so
//! those groups only carry their upstream table rows: disabling them is
//! accepted and rejects any request that still names the group's fields, which
//! is exactly what the generic gate must do. `scheduledRuns.enabled: false`
//! (the upstream `schedules` pseudo-feature) has no rpi carrier and is not
//! resolved here.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

/// One feature group: the parameters and actions it owns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeatureSurface {
    pub actions: &'static [&'static str],
    pub params: &'static [&'static str],
}

/// Upstream `SUBAGENT_FEATURES` (`disabled-features.ts:9-27` @ f8248a7d),
/// verbatim.
pub const SUBAGENT_FEATURES: &[(&str, FeatureSurface)] = &[
    (
        "agent-management",
        FeatureSurface {
            actions: &[
                "create",
                "update",
                "delete",
                "eject",
                "disable",
                "enable",
                "reset",
                "refine",
                "refine.show",
                "refine.rollback",
            ],
            params: &["config"],
        },
    ),
    (
        "watchdog",
        FeatureSurface {
            actions: &[
                "watchdog.status",
                "watchdog.check",
                "watchdog.configure",
                "watchdog.recommend-model",
            ],
            params: &["scope", "target", "thinking"],
        },
    ),
    (
        "panes",
        FeatureSurface {
            actions: &[
                "inspector.open",
                "inspector.command",
                "inspector.status",
                "inspector.close",
                "project.open",
                "project.status",
                "project.close",
            ],
            params: &["focus"],
        },
    ),
    (
        "missions",
        FeatureSurface {
            actions: &[
                "mission.create",
                "mission.list",
                "mission.show",
                "mission.update",
                "mission.resolve-decision",
                "mission.attach-run",
                "mission.close",
            ],
            params: &[
                "mission",
                "missionUpdate",
                "missionStatus",
                "missionScope",
                "missionId",
                "runMode",
                "runStatus",
                "summary",
            ],
        },
    ),
    (
        "lane-management",
        FeatureSurface {
            actions: &[
                "lane.status",
                "lane.recordMerge",
                "lane.recordSupersession",
                "worktree.discard",
                "worktree.cleanup",
            ],
            params: &[
                "handoffPath",
                "laneId",
                "merge",
                "supersession",
                "repo",
                "planId",
            ],
        },
    ),
    (
        "spawn-budget-grants",
        FeatureSurface {
            actions: &["grant-spawn-budget"],
            params: &["additional"],
        },
    ),
    (
        "preflight",
        FeatureSurface {
            actions: &[],
            params: &["preflight"],
        },
    ),
    (
        "lane-metadata",
        FeatureSurface {
            actions: &[],
            params: &["lane"],
        },
    ),
    (
        "gates",
        FeatureSurface {
            actions: &[],
            params: &["gate"],
        },
    ),
    (
        "usage-budgets",
        FeatureSurface {
            actions: &[],
            params: &["usageBudget"],
        },
    ),
    (
        "tool-budgets",
        FeatureSurface {
            actions: &[],
            params: &["toolBudget"],
        },
    ),
    (
        "control-overrides",
        FeatureSurface {
            actions: &[],
            params: &["control"],
        },
    ),
    (
        "extension-bindings",
        FeatureSurface {
            actions: &[],
            params: &["extensionBindings"],
        },
    ),
    (
        "external-machines",
        FeatureSurface {
            actions: &[],
            params: &["machine"],
        },
    ),
    (
        "session-sharing",
        FeatureSurface {
            actions: &[],
            params: &["share"],
        },
    ),
    (
        "workflow-scripts",
        FeatureSurface {
            actions: &["validate"],
            params: &[
                "workflow",
                "args",
                "preflight",
                "globalConcurrencyLimit",
                "maxSubagentSpawnsPerRun",
            ],
        },
    ),
];

fn feature_surface(name: &str) -> Option<&'static FeatureSurface> {
    SUBAGENT_FEATURES
        .iter()
        .find(|(feature, _)| *feature == name)
        .map(|(_, surface)| surface)
}

fn feature_names() -> Vec<&'static str> {
    SUBAGENT_FEATURES.iter().map(|(name, _)| *name).collect()
}

/// Upstream `validateDisabledFeatures` (`disabled-features.ts:53-64`):
/// accepts an absent value or an array of known, unduplicated feature names.
pub fn validate_disabled_features(value: Option<&Value>) -> Result<(), String> {
    let Some(value) = value else {
        return Ok(());
    };
    let Some(list) = value.as_array() else {
        return Err("config.disabledFeatures must be an array of feature names".to_string());
    };
    let mut seen = BTreeSet::new();
    for entry in list {
        // Schedules are turned off by `scheduledRuns.enabled: false` upstream.
        if entry.as_str() == Some("schedules") {
            return Err(
                "config.disabledFeatures does not accept \"schedules\"; set config.scheduledRuns.enabled to false instead"
                    .to_string(),
            );
        }
        let known = entry
            .as_str()
            .is_some_and(|name| feature_surface(name).is_some());
        if !known {
            return Err(format!(
                "config.disabledFeatures entry {} is not one of: {}",
                serde_json::to_string(entry).unwrap_or_default(),
                feature_names().join(", ")
            ));
        }
        if !seen.insert(entry.as_str().unwrap_or_default()) {
            return Err(format!(
                "config.disabledFeatures lists \"{}\" more than once",
                entry.as_str().unwrap_or_default()
            ));
        }
    }
    Ok(())
}

/// Disabled features, and each disabled parameter and action mapped to the
/// setting that disabled it (upstream `DisabledFeatureSurface`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DisabledFeatureSurface {
    pub features: BTreeSet<String>,
    pub params: BTreeMap<String, String>,
    pub actions: BTreeMap<String, String>,
}

impl DisabledFeatureSurface {
    /// Upstream `resolveDisabledFeatureSurface` (`disabled-features.ts:74-90`).
    /// A parameter shared with `workflow-scripts` is always attributed to
    /// `workflow-scripts`, whatever order the config lists the features in.
    pub fn resolve(disabled_features: &[String]) -> Self {
        let mut surface = Self::default();
        for feature in disabled_features {
            let Some(group) = feature_surface(feature) else {
                continue;
            };
            let disabled_by = format!("disabledFeatures \"{feature}\"");
            for param in group.params {
                if *feature == "workflow-scripts" || !surface.params.contains_key(*param) {
                    surface
                        .params
                        .insert((*param).to_string(), disabled_by.clone());
                }
            }
            for action in group.actions {
                surface
                    .actions
                    .insert((*action).to_string(), disabled_by.clone());
            }
            surface.features.insert(feature.clone());
        }
        surface
    }

    pub fn is_empty(&self) -> bool {
        self.features.is_empty()
    }

    /// Upstream `disabledFeatureUseError` (`disabled-features.ts:93-107`):
    /// why a request uses a disabled feature, or `None` when every requested
    /// field is enabled. `workflowScript` is the carrier upstream rejects
    /// under `workflow-scripts`; rpi refuses it unconditionally first
    /// (ADR-0016), so that branch is not reached from the tool entry.
    pub fn use_error(&self, request: &serde_json::Map<String, Value>) -> Option<String> {
        let action = request
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|action| !action.is_empty());
        if let Some(action) = action
            && let Some(disabled_by) = self.actions.get(action)
        {
            return Some(format!(
                "subagent action '{action}' is disabled by config {disabled_by}."
            ));
        }
        for (param, disabled_by) in &self.params {
            if request.get(param).is_some_and(|value| !value.is_null()) {
                return Some(format!(
                    "subagent option '{param}' is disabled by config {disabled_by}."
                ));
            }
        }
        None
    }
}

/// The per-call `options` bag form of the gate (upstream rejects a disabled
/// option by its `options.<key>` path and leaves it out of the valid list).
pub fn disabled_option_error(
    surface: &DisabledFeatureSurface,
    options: &serde_json::Map<String, Value>,
) -> Option<String> {
    for (key, disabled_by) in &surface.params {
        if options.contains_key(key) {
            return Some(format!(
                "subagent option 'options.{key}' is disabled by config {disabled_by}."
            ));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn list(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    /// Upstream `disabled-features.test.ts` "rejects known features only".
    #[test]
    fn validates_known_unduplicated_feature_names() {
        assert_eq!(validate_disabled_features(None), Ok(()));
        assert_eq!(validate_disabled_features(Some(&json!([]))), Ok(()));
        assert_eq!(
            validate_disabled_features(Some(&json!(["session-sharing", "gates"]))),
            Ok(())
        );
        assert_eq!(
            validate_disabled_features(Some(&json!("gates"))),
            Err("config.disabledFeatures must be an array of feature names".to_string())
        );
        assert_eq!(
            validate_disabled_features(Some(&json!(["schedules"]))),
            Err("config.disabledFeatures does not accept \"schedules\"; set config.scheduledRuns.enabled to false instead".to_string())
        );
        let error = validate_disabled_features(Some(&json!(["gates", "sharng"])))
            .expect_err("unknown feature");
        assert!(
            error.starts_with("config.disabledFeatures entry \"sharng\" is not one of: agent-management, watchdog, panes, missions, lane-management, spawn-budget-grants, preflight, lane-metadata, gates, usage-budgets, tool-budgets, control-overrides, extension-bindings, external-machines, session-sharing, workflow-scripts"),
            "{error}"
        );
        assert_eq!(
            validate_disabled_features(Some(&json!(["gates", 7]))),
            Err("config.disabledFeatures entry 7 is not one of: agent-management, watchdog, panes, missions, lane-management, spawn-budget-grants, preflight, lane-metadata, gates, usage-budgets, tool-budgets, control-overrides, extension-bindings, external-machines, session-sharing, workflow-scripts".to_string())
        );
        assert_eq!(
            validate_disabled_features(Some(&json!(["gates", "gates"]))),
            Err("config.disabledFeatures lists \"gates\" more than once".to_string())
        );
    }

    /// R110-S20 (#3323): `session-sharing` owns the `share` parameter; a
    /// request that uses it is rejected with the upstream wording and the
    /// setting stays reversible.
    #[test]
    fn session_sharing_disables_the_share_parameter() {
        let surface = DisabledFeatureSurface::resolve(&list(&["session-sharing"]));
        assert!(!surface.is_empty());
        assert_eq!(
            surface.use_error(
                json!({"agent": "worker", "task": "scan", "share": true})
                    .as_object()
                    .unwrap()
            ),
            Some("subagent option 'share' is disabled by config disabledFeatures \"session-sharing\".".to_string())
        );
        // A near miss must not name the option the setting removed.
        assert_eq!(
            surface.use_error(
                json!({"agent": "worker", "task": "scan", "shar": true})
                    .as_object()
                    .unwrap()
            ),
            None
        );
        // Removing the setting restores the parameter.
        assert!(DisabledFeatureSurface::resolve(&Vec::new()).is_empty());
        assert_eq!(
            DisabledFeatureSurface::resolve(&Vec::new()).use_error(
                json!({"agent": "worker", "task": "scan", "share": true})
                    .as_object()
                    .unwrap()
            ),
            None
        );
    }

    /// Upstream `GROUPS` rows: each feature owns its parameters/actions and
    /// the error names the setting.
    #[test]
    fn every_group_maps_its_params_and_actions_to_its_setting() {
        for (name, group) in SUBAGENT_FEATURES {
            let surface = DisabledFeatureSurface::resolve(&list(&[name]));
            for param in group.params {
                assert_eq!(
                    surface.params.get(*param).map(String::as_str),
                    Some(&*format!("disabledFeatures \"{name}\"")),
                    "{name} owns {param}"
                );
                let request =
                    json!({ "agent": "worker", "task": "scan", (param.to_string()): true });
                assert_eq!(
                    surface.use_error(request.as_object().unwrap()),
                    Some(format!(
                        "subagent option '{param}' is disabled by config disabledFeatures \"{name}\"."
                    ))
                );
                // The options-bag form.
                let options = json!({ (param.to_string()): true });
                assert_eq!(
                    disabled_option_error(&surface, options.as_object().unwrap()),
                    Some(format!(
                        "subagent option 'options.{param}' is disabled by config disabledFeatures \"{name}\"."
                    ))
                );
            }
            for action in group.actions {
                assert_eq!(
                    surface.actions.get(*action).map(String::as_str),
                    Some(&*format!("disabledFeatures \"{name}\"")),
                    "{name} owns {action}"
                );
                let request = json!({ "action": action });
                assert_eq!(
                    surface.use_error(request.as_object().unwrap()),
                    Some(format!(
                        "subagent action '{action}' is disabled by config disabledFeatures \"{name}\"."
                    ))
                );
            }
        }
        // A shared parameter is always attributed to workflow-scripts.
        let surface = DisabledFeatureSurface::resolve(&list(&["preflight", "workflow-scripts"]));
        assert_eq!(
            surface.params.get("preflight").map(String::as_str),
            Some("disabledFeatures \"workflow-scripts\"")
        );
        // An unrelated request passes.
        let surface = DisabledFeatureSurface::resolve(&list(&["gates", "usage-budgets"]));
        assert_eq!(
            surface.use_error(
                json!({"agent": "worker", "task": "scan", "model": "m"})
                    .as_object()
                    .unwrap()
            ),
            None
        );
        // A null placeholder is an omitted field (R110-S02).
        assert_eq!(
            surface.use_error(
                json!({"agent": "worker", "task": "scan", "gate": null})
                    .as_object()
                    .unwrap()
            ),
            None
        );
    }
}
