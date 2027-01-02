//! Model-family to maker mapping, runtime ownership, and avatar specification.
//!
//! An avatar shows the mark of the model's maker when the session reports a
//! model from a known family. When the tool the session runs in is not that
//! maker's own, the tool's mark rides on the avatar's corner. When no model is
//! reported, or the model is not in the table below, the avatar is the tool's
//! mark alone — never guessed from a fragment of a model name.
//!
//! Both tables live here so the core model, desktop views and accessibility
//! labels never drift.

use serde::{Deserialize, Serialize};

/// The maker of a model family that ships its mark in the build.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelMaker {
    Anthropic,
    OpenAi,
    Google,
}

impl ModelMaker {
    pub const ALL: [Self; 3] = [Self::Anthropic, Self::OpenAi, Self::Google];

    /// The maker's name as spoken and written in UI labels.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Anthropic => "Anthropic",
            Self::OpenAi => "OpenAI",
            Self::Google => "Google",
        }
    }
}

/// Whether `rest` ends or starts with a model-name token separator.
fn at_boundary(rest: &str) -> bool {
    rest.is_empty() || rest.starts_with(['-', '_', '.', ':', '@', ' '])
}

/// Whether `tail` starts with `prefix` followed by end-of-string or a token
/// boundary.
fn has_token_prefix(tail: &str, prefix: &str) -> bool {
    tail.strip_prefix(prefix).is_some_and(at_boundary)
}

/// An explicit maker named by a provider namespace segment (`anthropic/...`,
/// `openai/...`, `google/...`).
fn namespace_maker(segment: &str) -> Option<ModelMaker> {
    match segment {
        "anthropic" => Some(ModelMaker::Anthropic),
        "openai" => Some(ModelMaker::OpenAi),
        "google" | "google-ai" | "google-vertex" | "google_vertex" => Some(ModelMaker::Google),
        _ => None,
    }
}

/// A known multi-provider gateway or router namespace whose tail model id
/// names the upstream maker's model directly (unlike local/custom namespaces
/// such as `ollama/` or `lmstudio/` that may host unrelated distills or
/// fine-tunes).
fn is_trusted_aggregator_namespace(segment: &str) -> bool {
    matches!(
        segment,
        "openrouter"
            | "bedrock"
            | "aws-bedrock"
            | "vertex"
            | "vertex-ai"
            | "vertex_ai"
            | "azure"
            | "azure-openai"
            | "github"
            | "copilot"
            | "antigravity"
            | "cursor"
            | "opencode"
            | "vercel"
            | "litellm"
    )
}

/// Recognise the maker of a reported or launch model from an exact family
/// table.
///
/// The tail segment is matched only when there is no namespace prefix, or
/// every namespace prefix is a recognised maker namespace or known
/// multi-provider gateway (`openrouter/`, `vertex/`, `bedrock/`, …). Local or
/// custom namespaces (such as `ollama/claude-distill` or
/// `lmstudio/gemini-nano-ft`) and conflicting maker namespaces return `None`.
/// Never guesses from partial substrings.
pub fn model_maker(model: &str) -> Option<ModelMaker> {
    let normalized = model.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return None;
    }
    let parts: Vec<&str> = normalized.split('/').collect();
    let (&tail, prefixes) = parts.split_last()?;
    if tail.is_empty() {
        return None;
    }

    let mut explicit_ns: Option<ModelMaker> = None;
    for &seg in prefixes {
        if let Some(maker) = namespace_maker(seg) {
            if let Some(prev) = explicit_ns
                && prev != maker
            {
                return None;
            }
            explicit_ns = Some(maker);
        } else if !is_trusted_aggregator_namespace(seg) {
            return None;
        }
    }

    let detected = if has_token_prefix(tail, "claude") {
        Some(ModelMaker::Anthropic)
    } else if has_token_prefix(tail, "gemini") {
        Some(ModelMaker::Google)
    } else if has_token_prefix(tail, "o1")
        || has_token_prefix(tail, "o3")
        || has_token_prefix(tail, "o4")
        || has_token_prefix(tail, "gpt-oss")
        || has_token_prefix(tail, "codex-mini")
        || has_token_prefix(tail, "codex-1")
        || has_token_prefix(tail, "chatgpt-4o")
        || tail
            .strip_prefix("gpt-")
            .is_some_and(|rest| rest.starts_with(|ch: char| ch.is_ascii_digit()))
    {
        Some(ModelMaker::OpenAi)
    } else {
        None
    };

    match (explicit_ns, detected) {
        (Some(ns), Some(maker)) if ns != maker => None,
        (_, maker) => maker,
    }
}

/// The maker that owns a runtime when the tool is that maker's own.
/// Multi-vendor or third-party tools (`opencode`, `cursor`, `windsurf`,
/// `copilot`, `vscode`, `aider`, `goose`, `amp`, `docker-agent`, …) return
/// `None` so their mark rides on the avatar corner when a known model family is
/// reported.
pub fn native_maker_for_runtime(runtime: &str) -> Option<ModelMaker> {
    match runtime {
        "claude-code" | "claude-desktop" | "claude-browser" => Some(ModelMaker::Anthropic),
        "codex" | "codex-desktop" | "chatgpt" | "chatgpt-browser" => Some(ModelMaker::OpenAi),
        "antigravity" | "gemini-cli" => Some(ModelMaker::Google),
        _ => None,
    }
}

/// Whether the runtime's own label already names its maker or flagship model
/// family (so speaking `<Tool> by <Maker>` would repeat it).
pub fn runtime_names_maker(runtime: &str) -> bool {
    matches!(
        runtime,
        "claude-code" | "claude-desktop" | "claude-browser" | "gemini-cli"
    )
}

/// What sits at the centre of an agent's avatar disc.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum AvatarMark {
    /// The mark of the model's maker.
    Maker(ModelMaker),
    /// The mark of the tool (when no model is reported or the model's maker is
    /// not in the table).
    Runtime(String),
}

/// The primary mark and optional corner tool mark drawn for an agent.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AvatarSpec {
    pub primary: AvatarMark,
    /// Set only when `primary` is a `ModelMaker` and the runtime is not that
    /// maker's own tool. Omitted visually at resting pill size.
    pub corner_runtime: Option<String>,
}

impl AvatarSpec {
    /// Derive the avatar specification for an agent from its runtime and
    /// effective model (`AgentRecord::effective_model`).
    pub fn for_agent(runtime: &str, effective_model: Option<&str>) -> Self {
        if let Some(maker) = effective_model.and_then(model_maker) {
            let corner_runtime =
                (native_maker_for_runtime(runtime) != Some(maker)).then(|| runtime.to_owned());
            Self {
                primary: AvatarMark::Maker(maker),
                corner_runtime,
            }
        } else {
            Self {
                primary: AvatarMark::Runtime(runtime.to_owned()),
                corner_runtime: None,
            }
        }
    }

    /// Spoken origin matching what is drawn on the avatar, without parentheses:
    /// - Cross-vendor tool: `<Maker> in <Tool>`
    /// - Maker's own tool whose name does not say the maker: `<Tool> by <Maker>`
    /// - Maker's own tool whose name says it, or tool mark alone: `<Tool>`
    pub fn spoken_origin(&self, runtime: &str, tool_label: &str) -> String {
        match (&self.primary, &self.corner_runtime) {
            (AvatarMark::Maker(maker), Some(_)) => format!("{} in {tool_label}", maker.name()),
            (AvatarMark::Maker(maker), None) if !runtime_names_maker(runtime) => {
                format!("{tool_label} by {}", maker.name())
            }
            _ => tool_label.to_owned(),
        }
    }

    /// Full spoken accessible name for an avatar button: standing second, no
    /// parentheses, omitting the role clause when the agent holds none.
    pub fn spoken_avatar_name(
        &self,
        name: &str,
        standing_word: &str,
        runtime: &str,
        tool_label: &str,
        roles: &[String],
    ) -> String {
        let origin = self.spoken_origin(runtime, tool_label);
        if roles.is_empty() {
            format!("{name}, {standing_word}, {origin}")
        } else {
            format!("{name}, {standing_word}, {origin}, {}", roles.join(", "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::RUNTIMES;

    #[test]
    fn model_family_table_matches_exact_boundaries_and_never_guesses() {
        for model in [
            "claude",
            "claude-opus-4-5",
            "claude-sonnet-4-6",
            "claude-3.5-sonnet",
            "anthropic/claude-sonnet-4",
            "openrouter/anthropic/claude-opus-4-5",
            "CLAUDE-OPUS-4-5",
        ] {
            assert_eq!(model_maker(model), Some(ModelMaker::Anthropic), "{model}");
        }

        for model in [
            "gpt-4",
            "gpt-4o",
            "gpt-4.1-mini",
            "gpt-5",
            "gpt-5.1-codex",
            "gpt-5.4",
            "gpt-oss-120b",
            "o1",
            "o1-pro",
            "o3",
            "o3-mini",
            "o4-mini",
            "codex-mini-latest",
            "codex-1",
            "chatgpt-4o-latest",
            "openai/gpt-5.1-codex",
            "openai/o3",
        ] {
            assert_eq!(model_maker(model), Some(ModelMaker::OpenAi), "{model}");
        }

        for model in [
            "gemini",
            "gemini-2.5-pro",
            "gemini-2.5-flash",
            "gemini-3-pro",
            "google/gemini-2.5-pro",
            "google-vertex/gemini-2.5-flash",
        ] {
            assert_eq!(model_maker(model), Some(ModelMaker::Google), "{model}");
        }

        // Unrecognised, partial, or conflicting names must never be guessed.
        for unknown in [
            "",
            "   ",
            "opus",
            "sonnet",
            "haiku",
            "claudette",
            "my-claude-4",
            "gpt",
            "gptish",
            "my-gpt-4",
            "o",
            "o2",
            "o3pro",
            "o100",
            "codex",
            "geminid",
            "my-gemini",
            "llama-3.3-70b",
            "deepseek-r1",
            "qwen-2.5-coder",
            "openai/claude-sonnet-4",
            "anthropic/gpt-5",
            "google/claude-opus-4-5",
            "ollama/claude-distill",
            "lmstudio/gemini-nano-ft",
            "vllm/gpt-4o-mini",
            "local/claude-3-5-sonnet",
            "custom/o3-mini",
            "anthropic/openai/claude-sonnet-4",
        ] {
            assert_eq!(model_maker(unknown), None, "must not guess for {unknown:?}");
        }
        assert_eq!(
            model_maker("openrouter/anthropic/claude-sonnet-4-6"),
            Some(ModelMaker::Anthropic)
        );
        assert_eq!(
            model_maker("vertex/gemini-2.5-pro"),
            Some(ModelMaker::Google)
        );
        assert_eq!(
            model_maker("bedrock/anthropic/claude-opus-4-6"),
            Some(ModelMaker::Anthropic)
        );
    }

    #[test]
    fn every_registered_runtime_has_explicit_ownership_and_avatar_behaviour() {
        for spec in RUNTIMES {
            let native = native_maker_for_runtime(spec.name);
            match spec.name {
                "claude-code" | "claude-desktop" | "claude-browser" => {
                    assert_eq!(native, Some(ModelMaker::Anthropic), "{}", spec.name);
                }
                "codex" | "codex-desktop" | "chatgpt" | "chatgpt-browser" => {
                    assert_eq!(native, Some(ModelMaker::OpenAi), "{}", spec.name);
                }
                "antigravity" | "gemini-cli" => {
                    assert_eq!(native, Some(ModelMaker::Google), "{}", spec.name);
                }
                _ => {
                    assert_eq!(native, None, "third-party/multi-vendor tool {}", spec.name);
                }
            }

            // Without a model, every runtime falls back to its own tool mark.
            let no_model = AvatarSpec::for_agent(spec.name, None);
            assert_eq!(no_model.primary, AvatarMark::Runtime(spec.name.to_owned()));
            assert_eq!(no_model.corner_runtime, None);

            // With an unrecognised model, every runtime falls back to its tool mark.
            let unknown_model = AvatarSpec::for_agent(spec.name, Some("custom-local-model"));
            assert_eq!(
                unknown_model.primary,
                AvatarMark::Runtime(spec.name.to_owned())
            );
            assert_eq!(unknown_model.corner_runtime, None);
        }
    }

    #[test]
    fn avatar_corner_mark_appears_only_when_tool_is_not_model_makers_own() {
        // Maker's own tool: no corner mark.
        assert_eq!(
            AvatarSpec::for_agent("claude-code", Some("claude-opus-4-5")),
            AvatarSpec {
                primary: AvatarMark::Maker(ModelMaker::Anthropic),
                corner_runtime: None,
            }
        );
        assert_eq!(
            AvatarSpec::for_agent("codex", Some("gpt-5.1-codex")),
            AvatarSpec {
                primary: AvatarMark::Maker(ModelMaker::OpenAi),
                corner_runtime: None,
            }
        );
        assert_eq!(
            AvatarSpec::for_agent("antigravity", Some("gemini-2.5-pro")),
            AvatarSpec {
                primary: AvatarMark::Maker(ModelMaker::Google),
                corner_runtime: None,
            }
        );

        // Cross-vendor or multi-vendor tool: tool mark rides on the corner.
        assert_eq!(
            AvatarSpec::for_agent("opencode", Some("claude-sonnet-4-6")),
            AvatarSpec {
                primary: AvatarMark::Maker(ModelMaker::Anthropic),
                corner_runtime: Some("opencode".to_owned()),
            }
        );
        assert_eq!(
            AvatarSpec::for_agent("antigravity", Some("claude-sonnet-4-6")),
            AvatarSpec {
                primary: AvatarMark::Maker(ModelMaker::Anthropic),
                corner_runtime: Some("antigravity".to_owned()),
            }
        );
    }

    #[test]
    fn spoken_avatar_names_put_standing_second_with_no_parentheses() {
        let impl_role = vec!["Implementer".to_owned()];

        let cross = AvatarSpec::for_agent("opencode", Some("claude-sonnet-4-6"));
        assert_eq!(
            cross.spoken_avatar_name("helper", "working", "opencode", "OpenCode", &impl_role),
            "helper, working, Anthropic in OpenCode, Implementer"
        );

        let codex = AvatarSpec::for_agent("codex", Some("gpt-5.1-codex"));
        assert_eq!(
            codex.spoken_avatar_name("worker", "working", "codex", "Codex", &impl_role),
            "worker, working, Codex by OpenAI, Implementer"
        );

        let agy = AvatarSpec::for_agent("antigravity", Some("gemini-2.5-pro"));
        assert_eq!(
            agy.spoken_avatar_name(
                "builder",
                "needs input",
                "antigravity",
                "Antigravity CLI",
                &[]
            ),
            "builder, needs input, Antigravity CLI by Google"
        );

        let claude = AvatarSpec::for_agent("claude-code", Some("claude-opus-4-5"));
        assert_eq!(
            claude.spoken_avatar_name(
                "reviewer",
                "idle",
                "claude-code",
                "Claude Code",
                &["Reviewer".to_owned()]
            ),
            "reviewer, idle, Claude Code, Reviewer"
        );

        let no_model = AvatarSpec::for_agent("codex", None);
        assert_eq!(
            no_model.spoken_avatar_name("worker", "running", "codex", "Codex", &[]),
            "worker, running, Codex"
        );
    }
}
