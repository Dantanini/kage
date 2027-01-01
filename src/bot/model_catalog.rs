
use crate::config::DispatcherKind;

/// Speed / capability tier, vendor-agnostic. `Fast` is cheapest/quickest,
/// `Deep` is the most capable/slowest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelTier {
    /// Fastest / cheapest (haiku, gemini-flash-lite).
    Fast,
    /// Balanced default (sonnet, gemini-flash).
    Mid,
    /// Most capable / slowest (opus, gemini-pro, gpt-6-astra).
    Deep,
}

impl ModelTier {
    /// Short human label for display / debug.
    pub fn label(self) -> &'static str {
        match self {
            ModelTier::Fast => "fast",
            ModelTier::Mid => "mid",
            ModelTier::Deep => "deep",
        }
    }

    /// Capability rank — higher is more capable. `Deep`(2) > `Mid`(1) >
    /// `Fast`(0). Used to order the picker strongest-first and to compare
    /// tiers without relying on enum declaration order.
    pub fn rank(self) -> u8 {
        match self {
            ModelTier::Fast => 0,
            ModelTier::Mid => 1,
            ModelTier::Deep => 2,
        }
    }
}

/// One model in a vendor's catalog: its tier + the id passed to the
/// dispatcher (`--model <id>` for the CLIs, request body for the APIs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelEntry {
    /// Speed / capability tier.
    pub tier: ModelTier,
    /// Model id or alias handed to the dispatcher.
    pub id: &'static str,
}

/// Current flagship lineup per vendor, ordered Deep → Fast (strongest first,
/// so the picker shows the most capable option at the top). Single source of
/// truth — [`crate::bot::model_admin::known_models`] derives its list here.
pub fn catalog(kind: DispatcherKind) -> &'static [ModelEntry] {
    use ModelTier::{Deep, Fast, Mid};
    match kind {
        DispatcherKind::Claude => &[
            ModelEntry { tier: Deep, id: "fable" },
            ModelEntry { tier: Deep, id: "opus" },
            ModelEntry { tier: Mid, id: "sonnet" },
            ModelEntry { tier: Fast, id: "haiku" },
        ],
        // Codex CLI + JSON-RPC app-server. Keep only the current lineup in
        // the fallback, matching the live picker's lifecycle filtering:
        // 6.1 Sol (latest workhorse), Astra (frontier), Luna (fast).
        // For maintenance-free "always latest", write
        // `model: latest` instead (omits the model → codex's own
        // auto-updated default; see [`resolve_model_field`]).
        DispatcherKind::Codex | DispatcherKind::CodexAppServer => &[
            ModelEntry { tier: Deep, id: "gpt-6.1-sol" },
            ModelEntry { tier: Deep, id: "gpt-6-astra" },
            ModelEntry { tier: Fast, id: "gpt-6-luna" },
        ],
        DispatcherKind::Gemini => &[
            ModelEntry { tier: Deep, id: "gemini-3.1-pro" },
            ModelEntry { tier: Mid, id: "gemini-3.5-flash" },
            ModelEntry { tier: Fast, id: "gemini-3-flash-lite" },
        ],
        // OpenAI HTTP API (API-key path; kept off the picker per the
        // subscription rule, but catalogued for completeness).

        // Local Ollama-compatible model.

    }
}

/// All model ids for a vendor (Deep → Fast order) — the list the `/model`
/// picker renders.
pub fn model_ids(kind: DispatcherKind) -> Vec<&'static str> {
    catalog(kind).iter().map(|e| e.id).collect()
}

/// The model id for a vendor at a given tier, if that vendor offers it.
/// (Codex/OpenAI/Local have no `Fast` tier, so this returns `None` there.)
pub fn model_for(kind: DispatcherKind, tier: ModelTier) -> Option<&'static str> {
    catalog(kind).iter().find(|e| e.tier == tier).map(|e| e.id)
}

/// The tier of a given model id within a vendor's catalog, if known.
pub fn tier_of(kind: DispatcherKind, model: &str) -> Option<ModelTier> {
    catalog(kind).iter().find(|e| e.id == model).map(|e| e.tier)
}

/// Vendor-neutral sentinel an operator can write as a job/pipeline-stage
/// `model` value to mean "always use this vendor's current latest", resolved
/// per vendor by [`resolve_model_field`].
pub const LATEST: &str = "latest";

/// How a resolved `model` field should be handed to the dispatcher factory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelExpr {
    /// Pass this concrete id/alias to the dispatcher as its `--model` /
    /// thread-start model / request-body model.
    Pinned(String),
    /// Omit the model override entirely — let the vendor's CLI/server default
    /// (which the vendor keeps current) decide. For codex this IS "latest".
    VendorDefault,
}

/// Resolve a schedule.yaml `model` field into the concrete expression the
/// dispatcher factory should use.
///
/// A non-sentinel value passes through unchanged as [`ModelExpr::Pinned`]
/// (claude/gemini aliases already ride their own latest-tracking; explicit
/// ids are honoured verbatim). The [`LATEST`] sentinel resolves per each
/// vendor's own always-current mechanism (see the module-level strategy note):
/// - **Codex / CodexAppServer** → [`ModelExpr::VendorDefault`] (omit the model
///   so codex uses the default OpenAI auto-bumps — the maintenance-free path).
/// - **Claude** → the flagship alias (Deep tier, e.g. `fable`), which the
///   claude CLI itself auto-resolves to the newest release.
/// - **Gemini / OpenAI / Local** → the catalog flagship id (Deep tier; falls
///   back to the first catalogued entry). Gemini's own `-latest` aliases are
///   deliberately NOT used here — they can point at preview/experimental
///   builds we don't auto-adopt in a live service.
pub fn resolve_model_field(kind: DispatcherKind, raw: &str) -> ModelExpr {
    if raw != LATEST {
        return ModelExpr::Pinned(raw.to_string());
    }
    // Exhaustive on purpose: a `_` arm here would quietly hand a brand-new
    // vendor the pin-the-deepest-catalog-entry path, which is right for some
    // vendors and wrong for others, with nothing to say which.
    match kind {
        // These two resolve "latest" themselves, and their own default is
        // the one we want.
        DispatcherKind::Codex | DispatcherKind::CodexAppServer => ModelExpr::VendorDefault,
        DispatcherKind::Claude | DispatcherKind::Gemini => model_for(kind, ModelTier::Deep)
            .or_else(|| catalog(kind).first().map(|e| e.id))
            .map(|id| ModelExpr::Pinned(id.to_string()))
            // Every vendor has ≥1 catalog entry, so this fallback is defensive.
            .unwrap_or(ModelExpr::VendorDefault),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 不再自己留一份：用唯一那份 DispatcherKind::ALL。
    const ALL_KINDS: &[DispatcherKind] = DispatcherKind::ALL;

    #[test]
    fn every_vendor_has_at_least_one_model() {
        for &kind in ALL_KINDS {
            assert!(!catalog(kind).is_empty(), "empty catalog for {kind:?}");
        }
    }

    #[test]
    fn model_ids_match_catalog_order() {
        for &kind in ALL_KINDS {
            let ids: Vec<&str> = catalog(kind).iter().map(|e| e.id).collect();
            assert_eq!(model_ids(kind), ids, "model_ids drifted from catalog for {kind:?}");
        }
    }

    #[test]
    fn catalog_ordered_strongest_first() {
        // Picker UX: strongest model at the top. Single-model vendors
        // (Openai/Local have only a Mid tier) satisfy this trivially.
        for &kind in ALL_KINDS {
            let ranks: Vec<u8> = catalog(kind).iter().map(|e| e.tier.rank()).collect();
            let mut descending = ranks.clone();
            descending.sort_unstable_by(|a, b| b.cmp(a));
            assert_eq!(ranks, descending, "catalog for {kind:?} not strongest-first: {ranks:?}");
        }
    }

    #[test]
    fn claude_uses_aliases_not_pinned_versions() {
        let ids = model_ids(DispatcherKind::Claude);
        assert_eq!(ids, vec!["fable", "opus", "sonnet", "haiku"]);
        for id in ids {
            assert!(!id.contains('-'), "claude id {id:?} looks pinned, expected an alias");
        }
    }

    #[test]
    fn gemini_pins_current_gen_3_versions() {
        let ids = model_ids(DispatcherKind::Gemini);
        assert!(ids.iter().all(|id| id.starts_with("gemini-3")), "expected gen-3 gemini ids, got {ids:?}");
    }

    #[test]
    fn codex_and_app_server_share_lineup() {
        assert_eq!(model_ids(DispatcherKind::Codex), model_ids(DispatcherKind::CodexAppServer));
    }

    #[test]
    fn codex_floor_contains_only_the_current_lineup() {
        for kind in [DispatcherKind::Codex, DispatcherKind::CodexAppServer] {
            assert_eq!(
                model_ids(kind),
                vec!["gpt-6.1-sol", "gpt-6-astra", "gpt-6-luna"],
                "live fetch 失敗時也不能讓舊代模型重新出現在 /model"
            );
        }
    }

    /// The fallback may only contain ids this account's live response
    /// recognizes. Old ids are allowed upstream but deliberately excluded by
    /// the exact-lineup test above; this guard catches invented/unselectable
    /// replacements.
    #[test]
    fn the_floor_only_lists_models_this_deploy_can_select() {
        const OFFERED_HERE: &[&str] = &[
            "gpt-6.1-sol",
            "gpt-6-astra",
            "gpt-6-sol",
            "gpt-6-luna",
            "gpt-5.6-sol",
            "gpt-5.6-terra",
            "gpt-5.6-luna",
            "gpt-5.5",
        ];
        for kind in [DispatcherKind::Codex, DispatcherKind::CodexAppServer] {
            for id in model_ids(kind) {
                assert!(
                    OFFERED_HERE.contains(&id),
                    "{kind:?} 的地板列了 {id}，但這個帳號的 codex 目前拿不到它。\
                     地板是 fetch 失敗時唯一剩下的清單，列了按不動的型號\
                     等於發一顆壞掉的按鈕"
                );
            }
        }
    }

    #[test]
    fn latest_sentinel_passthrough_for_concrete_ids() {
        // A non-sentinel value is honoured verbatim for every vendor.
        assert_eq!(
            resolve_model_field(DispatcherKind::Claude, "opus"),
            ModelExpr::Pinned("opus".into())
        );
        assert_eq!(
            resolve_model_field(DispatcherKind::CodexAppServer, "gpt-5.6-sol"),
            ModelExpr::Pinned("gpt-5.6-sol".into())
        );
    }

    #[test]
    fn latest_sentinel_omits_model_for_codex() {
        assert_eq!(
            resolve_model_field(DispatcherKind::Codex, LATEST),
            ModelExpr::VendorDefault
        );
        assert_eq!(
            resolve_model_field(DispatcherKind::CodexAppServer, LATEST),
            ModelExpr::VendorDefault
        );
    }

    #[test]
    fn latest_sentinel_pins_flagship_for_alias_and_pinned_vendors() {
        // Claude → its Deep-tier alias (auto-latest via the CLI).
        assert_eq!(
            resolve_model_field(DispatcherKind::Claude, LATEST),
            ModelExpr::Pinned("fable".into())
        );
        // Gemini → catalog flagship (stable pin, NOT the vendor -latest alias).
        assert_eq!(
            resolve_model_field(DispatcherKind::Gemini, LATEST),
            ModelExpr::Pinned("gemini-3.1-pro".into())
        );
    }

    #[test]
    fn model_for_tier_roundtrips_with_tier_of() {
        // A tier may hold several models (claude Deep: fable + opus);
        // model_for resolves to the FIRST of that tier (catalog is
        // strongest-first), while tier_of recovers every entry's tier.
        for &kind in ALL_KINDS {
            for entry in catalog(kind) {
                assert_eq!(tier_of(kind, entry.id), Some(entry.tier));
                let first_of_tier = catalog(kind)
                    .iter()
                    .find(|e| e.tier == entry.tier)
                    .map(|e| e.id);
                assert_eq!(model_for(kind, entry.tier), first_of_tier);
            }
        }
    }

    #[test]
    fn tier_of_unknown_model_is_none() {
        assert_eq!(tier_of(DispatcherKind::Claude, "definitely-not-a-model"), None);
    }

    #[test]
    fn claude_tiers_map_to_expected_aliases() {
        // Deep tier: fable is first (strongest), opus remains selectable.
        assert_eq!(model_for(DispatcherKind::Claude, ModelTier::Deep), Some("fable"));
        assert_eq!(model_for(DispatcherKind::Claude, ModelTier::Mid), Some("sonnet"));
        assert_eq!(model_for(DispatcherKind::Claude, ModelTier::Fast), Some("haiku"));
    }
}
