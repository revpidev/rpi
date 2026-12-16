//! Port of `packages/coding-agent/src/extensions/llama/model-kind.ts`
//! @ pi v1.10.0 (23b38e60): kinds of llama.cpp router models (preset, models
//! directory, Hugging Face cache) and the order and labels Pi lists them
//! with.

use super::client::LlamaModelInfo;

/// Where a router model comes from (`LlamaModelKind`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlamaModelKind {
    Preset,
    ModelsDir,
    Cache,
    /// A cache entry from a repository a preset loads: the same model
    /// without the preset's settings.
    PresetRepo {
        preset: String,
    },
    /// A cache entry from a preset's draft repository.
    PresetDraft {
        preset: String,
    },
    /// A server that reports no known source, such as a single-model
    /// llama-server.
    Unknown,
}

/// A catalog entry with its kind (`LlamaCatalogEntry`).
#[derive(Debug, Clone, PartialEq)]
pub struct LlamaCatalogEntry {
    pub model: LlamaModelInfo,
    pub kind: LlamaModelKind,
}

struct PresetRepo {
    preset: String,
    /// Lowercase `owner/name` or `owner/name:tag`, as the preset names it.
    repo: String,
}

/// Each catalog entry with its kind, in catalog order
/// (`classifyLlamaModels`).
pub fn classify_llama_models(catalog: &[LlamaModelInfo]) -> Vec<LlamaCatalogEntry> {
    let repos = preset_repos(catalog, "--hf-repo");
    let drafts = preset_repos(catalog, "--hf-repo-draft");
    catalog
        .iter()
        .map(|model| LlamaCatalogEntry {
            model: model.clone(),
            kind: kind_of(model, &repos, &drafts),
        })
        .collect()
}

fn preset_repos(catalog: &[LlamaModelInfo], flag: &str) -> Vec<PresetRepo> {
    let mut repos = Vec::new();
    for model in catalog {
        if model.source.as_deref() != Some("preset") {
            continue;
        }
        let args = &model.status.args;
        for index in 0..args.len().saturating_sub(1) {
            if args[index] == flag {
                repos.push(PresetRepo {
                    preset: model.id.clone(),
                    repo: args[index + 1].to_lowercase(),
                });
            }
        }
    }
    repos
}

fn kind_of(model: &LlamaModelInfo, repos: &[PresetRepo], drafts: &[PresetRepo]) -> LlamaModelKind {
    match model.source.as_deref() {
        Some("preset") => LlamaModelKind::Preset,
        Some("models_dir") => LlamaModelKind::ModelsDir,
        Some("cache") => {
            if let Some(repo) = repos
                .iter()
                .find(|entry| cache_entry_of(&model.id, &entry.repo))
            {
                return LlamaModelKind::PresetRepo {
                    preset: repo.preset.clone(),
                };
            }
            match drafts
                .iter()
                .find(|entry| cache_entry_of(&model.id, &entry.repo))
            {
                Some(draft) => LlamaModelKind::PresetDraft {
                    preset: draft.preset.clone(),
                },
                None => LlamaModelKind::Cache,
            }
        }
        _ => LlamaModelKind::Unknown,
    }
}

/// Cache IDs are `owner/name:tag`. A preset naming no tag lets llama.cpp pick
/// the quantization, so every cached tag of that repository counts.
fn cache_entry_of(id: &str, repo: &str) -> bool {
    let lower = id.to_lowercase();
    if repo.contains(':') {
        lower == repo
    } else {
        lower.starts_with(&format!("{repo}:"))
    }
}

/// `Model.rank`: presets and own model files first, then cache entries, then
/// the preset's second entries.
pub fn llama_model_rank(kind: &LlamaModelKind) -> i32 {
    match kind {
        LlamaModelKind::Preset | LlamaModelKind::ModelsDir | LlamaModelKind::Unknown => 0,
        LlamaModelKind::Cache => 1,
        LlamaModelKind::PresetRepo { .. } => 2,
        LlamaModelKind::PresetDraft { .. } => 3,
    }
}

/// `Model.label`: the kind in a few words, naming the preset for its second
/// entries.
pub fn llama_model_label(kind: &LlamaModelKind) -> Option<String> {
    match kind {
        LlamaModelKind::Preset => Some("preset".to_owned()),
        LlamaModelKind::ModelsDir => Some("models-dir".to_owned()),
        LlamaModelKind::Cache => Some("hf cache".to_owned()),
        LlamaModelKind::PresetRepo { preset } => Some(format!("hf cache · same repo as {preset}")),
        LlamaModelKind::PresetDraft { preset } => Some(format!("hf cache · draft for {preset}")),
        LlamaModelKind::Unknown => None,
    }
}

/// Order of `/model` and `/llama`: loaded models first, then by rank, then by
/// ID.
pub fn compare_llama_entries(
    left: &LlamaCatalogEntry,
    right: &LlamaCatalogEntry,
) -> std::cmp::Ordering {
    (llama_model_is_loaded(&right.model) as i32)
        .cmp(&(llama_model_is_loaded(&left.model) as i32))
        .then_with(|| llama_model_rank(&left.kind).cmp(&llama_model_rank(&right.kind)))
        .then_with(|| left.model.id.cmp(&right.model.id))
}

/// Loaded or sleeping (llama.cpp's idle state, which the next request wakes
/// from).
pub fn llama_model_is_loaded(model: &LlamaModelInfo) -> bool {
    model.status.value == "loaded" || model.status.value == "sleeping"
}

#[cfg(test)]
mod tests {
    use super::super::client::{LlamaModelStatus, LlamaModelStatusValue};
    use super::*;

    fn model(id: &str, source: Option<&str>, status: &str, args: &[&str]) -> LlamaModelInfo {
        LlamaModelInfo {
            id: id.to_owned(),
            source: source.map(str::to_owned),
            status: LlamaModelStatus {
                value: status.to_owned(),
                args: args.iter().map(|arg| (*arg).to_owned()).collect(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn classifies_preset_models_dir_cache_and_preset_repo_entries() {
        let catalog = vec![
            model(
                "qwen3.8",
                Some("preset"),
                LlamaModelStatusValue::UNLOADED,
                &["llama-server", "--hf-repo", "Qwen/Qwen3.8-GGUF"],
            ),
            model(
                "local.gguf",
                Some("models_dir"),
                LlamaModelStatusValue::UNLOADED,
                &[],
            ),
            model(
                "Qwen/Qwen3.8-GGUF:Q4_K_M",
                Some("cache"),
                LlamaModelStatusValue::UNLOADED,
                &[],
            ),
            model(
                "other/repo:Q8_0",
                Some("cache"),
                LlamaModelStatusValue::UNLOADED,
                &[],
            ),
            model(
                "draft/repo:Q4",
                Some("cache"),
                LlamaModelStatusValue::UNLOADED,
                &[],
            ),
            model("single", None, LlamaModelStatusValue::LOADED, &[]),
        ];
        let entries = classify_llama_models(&catalog);
        assert_eq!(entries[0].kind, LlamaModelKind::Preset);
        assert_eq!(llama_model_rank(&entries[0].kind), 0);
        assert_eq!(
            llama_model_label(&entries[0].kind).as_deref(),
            Some("preset")
        );
        assert_eq!(entries[1].kind, LlamaModelKind::ModelsDir);
        assert_eq!(
            llama_model_label(&entries[1].kind).as_deref(),
            Some("models-dir")
        );
        assert_eq!(
            entries[2].kind,
            LlamaModelKind::PresetRepo {
                preset: "qwen3.8".to_owned()
            }
        );
        assert_eq!(llama_model_rank(&entries[2].kind), 2);
        assert_eq!(
            llama_model_label(&entries[2].kind).as_deref(),
            Some("hf cache · same repo as qwen3.8")
        );
        assert_eq!(entries[3].kind, LlamaModelKind::Cache);
        assert_eq!(llama_model_rank(&entries[3].kind), 1);
        assert_eq!(
            llama_model_label(&entries[3].kind).as_deref(),
            Some("hf cache")
        );
        assert_eq!(entries[4].kind, LlamaModelKind::Cache);
        assert_eq!(entries[5].kind, LlamaModelKind::Unknown);
        assert_eq!(llama_model_label(&entries[5].kind), None);
    }

    #[test]
    fn draft_repo_cache_entries_rank_after_preset_repo_entries() {
        let catalog = vec![
            model(
                "main",
                Some("preset"),
                LlamaModelStatusValue::UNLOADED,
                &["--hf-repo", "org/main", "--hf-repo-draft", "org/draft"],
            ),
            model(
                "org/draft:Q4",
                Some("cache"),
                LlamaModelStatusValue::UNLOADED,
                &[],
            ),
        ];
        let entries = classify_llama_models(&catalog);
        assert_eq!(
            entries[1].kind,
            LlamaModelKind::PresetDraft {
                preset: "main".to_owned()
            }
        );
        assert_eq!(llama_model_rank(&entries[1].kind), 3);
        assert_eq!(
            llama_model_label(&entries[1].kind).as_deref(),
            Some("hf cache · draft for main")
        );
    }

    #[test]
    fn compare_orders_loaded_then_rank_then_id() {
        let catalog = vec![
            model(
                "z-cache",
                Some("cache"),
                LlamaModelStatusValue::UNLOADED,
                &[],
            ),
            model(
                "a-cache",
                Some("cache"),
                LlamaModelStatusValue::UNLOADED,
                &[],
            ),
            model(
                "preset-b",
                Some("preset"),
                LlamaModelStatusValue::UNLOADED,
                &[],
            ),
            model(
                "preset-a",
                Some("preset"),
                LlamaModelStatusValue::UNLOADED,
                &[],
            ),
            model("loaded-z", None, LlamaModelStatusValue::LOADED, &[]),
            model("sleeping-a", None, LlamaModelStatusValue::SLEEPING, &[]),
        ];
        let mut entries = classify_llama_models(&catalog);
        entries.sort_by(compare_llama_entries);
        let ids: Vec<&str> = entries
            .iter()
            .map(|entry| entry.model.id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                "loaded-z",
                "sleeping-a",
                "preset-a",
                "preset-b",
                "a-cache",
                "z-cache"
            ]
        );
    }
}
