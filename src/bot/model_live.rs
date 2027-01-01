
use std::collections::{HashMap, HashSet};
use std::sync::{OnceLock, RwLock};

/// One model as the vendor describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveModel {
    /// Id to pass to the CLI (`gpt-6-astra`).
    pub id: String,
    /// Human label the vendor uses (`GPT-6-Astra`).
    pub display_name: String,
    /// One-line description from the vendor, when it gives one.
    pub description: String,
    /// Reasoning tiers this model accepts. Empty = vendor did not say.
    ///
    /// Worth keeping: `/effort` can otherwise hand a model a tier it does not
    /// support, which fails at dispatch time rather than at selection time.
    pub efforts: Vec<String>,
}

pub fn from_codex_model_list(result: &serde_json::Value) -> Vec<LiveModel> {
    let Some(rows) = result.get("data").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let models: Vec<LiveModel> = rows
        .iter()
        .filter(|m| !m.get("hidden").and_then(serde_json::Value::as_bool).unwrap_or(false))
        .filter_map(|m| {
            let id = m.get("id").and_then(|v| v.as_str())?.to_string();
            Some(LiveModel {
                display_name: m
                    .get("displayName")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&id)
                    .to_string(),
                description: m
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                efforts: m
                    .get("supportedReasoningEfforts")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|e| {
                                e.get("reasoningEffort").and_then(|v| v.as_str()).map(String::from)
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                id,
            })
        })
        .collect();
    keep_current_generations(models)
}

/// Where a codex model says it is in its life.
///
/// Codex keeps superseded models selectable and marks them in the prose
/// description rather than with a structured lifecycle field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lifecycle {
    /// Nothing in the description says it was replaced.
    Current,
    /// "Previous generation …" / "Older …": a newer model replaced it.
    Superseded,
    /// "Legacy …": on its way out.
    Legacy,
}

fn codex_lifecycle(description: &str) -> Lifecycle {
    let description = description.trim_start().to_ascii_lowercase();
    if description.starts_with("legacy") {
        Lifecycle::Legacy
    } else if description.starts_with("previous generation") || description.starts_with("older") {
        Lifecycle::Superseded
    } else {
        Lifecycle::Current
    }
}

/// `gpt-6.2-astra` → (`gpt-astra`, `[6, 2]`): the id without its version
/// segment, and that version. An id with no version segment is a family of
/// its own.
fn codex_family(id: &str) -> (String, Vec<u32>) {
    let mut parts: Vec<&str> = id.split('-').collect();
    let is_version = |p: &&str| {
        p.starts_with(|c: char| c.is_ascii_digit())
            && p.chars().all(|c| c.is_ascii_digit() || c == '.')
    };
    let Some(at) = parts.iter().position(is_version) else {
        return (id.to_string(), Vec::new());
    };
    let version = parts.remove(at).split('.').filter_map(|n| n.parse().ok()).collect();
    (parts.join("-"), version)
}

/// `/model` is a current-model picker, not an archive of old pins, so
/// superseded and legacy models stay out — except that a client too old for
/// a family's newest model is shown only that family's superseded members,
/// and dropping all of them makes the whole family vanish from the picker.
/// A family with no current member therefore keeps its newest superseded
/// model. Legacy models never stand in. Vendor order is kept.
fn keep_current_generations(models: Vec<LiveModel>) -> Vec<LiveModel> {
    let tagged: Vec<(Lifecycle, String, Vec<u32>)> = models
        .iter()
        .map(|m| {
            let (family, version) = codex_family(&m.id);
            (codex_lifecycle(&m.description), family, version)
        })
        .collect();
    let current: HashSet<&str> = tagged
        .iter()
        .filter(|(life, _, _)| *life == Lifecycle::Current)
        .map(|(_, family, _)| family.as_str())
        .collect();
    let mut stand_in: HashMap<&str, usize> = HashMap::new();
    for (i, (life, family, version)) in tagged.iter().enumerate() {
        if *life != Lifecycle::Superseded || current.contains(family.as_str()) {
            continue;
        }
        match stand_in.get(family.as_str()) {
            Some(&kept) if tagged[kept].2 >= *version => {}
            _ => {
                stand_in.insert(family.as_str(), i);
            }
        }
    }
    let keep: Vec<bool> = tagged
        .iter()
        .enumerate()
        .map(|(i, (life, family, _))| match life {
            Lifecycle::Current => true,
            Lifecycle::Superseded => stand_in.get(family.as_str()) == Some(&i),
            Lifecycle::Legacy => false,
        })
        .collect();
    models
        .into_iter()
        .zip(keep)
        .filter_map(|(m, keep)| keep.then_some(m))
        .collect()
}

fn cache() -> &'static RwLock<HashMap<String, Vec<LiveModel>>> {
    static C: OnceLock<RwLock<HashMap<String, Vec<LiveModel>>>> = OnceLock::new();
    C.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Remember what a vendor just told us. Empty lists are ignored: a vendor that
/// answered with nothing must not wipe a good list.
pub fn record(vendor: crate::bot::vendor::Vendor, models: Vec<LiveModel>) {
    if models.is_empty() {
        return;
    }
    if let Ok(mut m) = cache().write() {
        m.insert(vendor.key().to_string(), models);
    }
}

/// What the vendor last reported, if anything.
pub fn latest(vendor: crate::bot::vendor::Vendor) -> Option<Vec<LiveModel>> {
    cache().read().ok()?.get(vendor.key()).cloned()
}

/// Model ids to offer for `kind` — live list when we have one, catalog
/// otherwise.
///
/// Never empty as long as the catalog is not: the picker must always have
/// something to show.
pub fn ids_for(kind: crate::config::DispatcherKind) -> Vec<String> {
    if let Some(v) = vendor_of(kind)
        && let Some(live) = latest(v)
        && !live.is_empty()
    {
        return live.into_iter().map(|m| m.id).collect();
    }
    crate::bot::model_catalog::model_ids(kind)
        .into_iter()
        .map(String::from)
        .collect()
}

/// Which vendor answers for a dispatcher kind.
pub fn vendor_of(kind: crate::config::DispatcherKind) -> Option<crate::bot::vendor::Vendor> {
    use crate::bot::vendor::Vendor;
    use crate::config::DispatcherKind as K;
    match kind {
        K::Claude => Some(Vendor::Claude),
        K::Codex | K::CodexAppServer => Some(Vendor::Codex),
        K::Gemini => Some(Vendor::Gemini),
    }
}

/// Ids the live list has that the static catalog does not.
///
/// This is the line that answers 「免得我以為我用到舊模型」: if the vendor
/// offers something kage never heard of, say so instead of silently
/// continuing to show the old three.
pub fn missing_from_catalog(kind: crate::config::DispatcherKind) -> Vec<String> {
    let Some(v) = vendor_of(kind) else {
        return Vec::new();
    };
    let Some(live) = latest(v) else {
        return Vec::new();
    };
    let known: Vec<&str> = crate::bot::model_catalog::model_ids(kind);
    live.into_iter()
        .filter(|m| !known.contains(&m.id.as_str()))
        .map(|m| m.id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot::vendor::Vendor;
    use crate::config::DispatcherKind;
    use serde_json::json;

    fn live_payload() -> serde_json::Value {
        json!({"data":[
            {"id":"gpt-6-astra","displayName":"GPT-6-Astra",
             "description":"Our most capable model for complex, demanding work.",
             "hidden":false,
             "supportedReasoningEfforts":[{"reasoningEffort":"low"},{"reasoningEffort":"max"},
                                          {"reasoningEffort":"ultra"}]},
            {"id":"gpt-5.6-luna","displayName":"GPT-5.6-Luna",
             "description":"Fast and affordable agentic coding model.","hidden":false,
             "supportedReasoningEfforts":[{"reasoningEffort":"low"},{"reasoningEffort":"max"}]},
            {"id":"secret-internal","displayName":"Hidden","hidden":true}
        ]})
    }

    #[test]
    fn the_live_payload_parses_and_drops_hidden_models() {
        let m = from_codex_model_list(&live_payload());
        assert_eq!(m.len(), 2, "hidden:true 是廠商在說『不要放進選單』");
        assert_eq!(m[0].id, "gpt-6-astra");
        assert_eq!(m[0].display_name, "GPT-6-Astra");
        assert_eq!(m[1].efforts, vec!["low", "max"]);
        assert!(m[0].efforts.contains(&"ultra".to_string()));
    }

    #[test]
    fn old_codex_generations_do_not_reach_the_picker() {
        let payload = json!({"data":[
            {"id":"gpt-6.1-sol","displayName":"GPT-6.1-Sol",
             "description":"Latest workhorse model for coding and everyday work.","hidden":false},
            {"id":"gpt-6-astra","displayName":"GPT-6-Astra",
             "description":"Frontier intelligence for the most demanding work.","hidden":false},
            {"id":"gpt-6-sol","displayName":"GPT-6-Sol",
             "description":"Previous generation workhorse model.","hidden":false},
            {"id":"gpt-6-luna","displayName":"GPT-6-Luna",
             "description":"Fast and affordable model for easier tasks.","hidden":false},
            {"id":"gpt-5.6-sol","displayName":"GPT-5.6-Sol",
             "description":"Older generation workhorse model.","hidden":false},
            {"id":"gpt-5.5","displayName":"GPT-5.5",
             "description":"Legacy model.","hidden":false}
        ]});

        let ids: Vec<String> = from_codex_model_list(&payload)
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(
            ids,
            vec!["gpt-6.1-sol", "gpt-6-astra", "gpt-6-luna"],
            "Previous generation / Older / Legacy 型號不該留在 /model"
        );
    }

    /// A list as a client too old for a family's newest model receives it:
    /// every visible member of that family is marked previous generation,
    /// and the model replacing them is not in the list at all.
    fn superseded_family_payload() -> serde_json::Value {
        json!({"data":[
            {"id":"gpt-6.2-sol","displayName":"GPT-6.2-Sol",
             "description":"Fast, go-to model for coding and everyday work.","hidden":false},
            {"id":"gpt-6.2-astra","displayName":"GPT-6.2-Astra",
             "description":"Previous generation model for complex coding and professional work.","hidden":false},
            {"id":"gpt-6.1-terra","displayName":"GPT-6.1 Terra",
             "description":"Efficient model that excels at visual understanding and computer use.","hidden":false},
            {"id":"gpt-6.1-sol","displayName":"GPT-6.1-Sol",
             "description":"Previous generation model for coding and everyday work.","hidden":false},
            {"id":"gpt-6-astra","displayName":"GPT-6-Astra",
             "description":"Previous generation model for complex coding and professional work.","hidden":false},
            {"id":"gpt-6-sol","displayName":"GPT-6-Sol",
             "description":"Legacy model for coding and everyday work.","hidden":false},
            {"id":"gpt-6-luna","displayName":"GPT-6-Luna",
             "description":"Fast and affordable model for easier tasks.","hidden":false},
            {"id":"gpt-5.6-luna","displayName":"GPT-5.6-Luna",
             "description":"Legacy fast model for simpler tasks.","hidden":false}
        ]})
    }

    fn ids(payload: &serde_json::Value) -> Vec<String> {
        from_codex_model_list(payload).into_iter().map(|m| m.id).collect()
    }

    #[test]
    fn a_family_with_no_current_model_keeps_its_newest_previous_generation() {
        assert_eq!(
            ids(&superseded_family_payload()),
            vec!["gpt-6.2-sol", "gpt-6.2-astra", "gpt-6.1-terra", "gpt-6-luna"],
            "整個系列都被標上一代時要留最新的那個，不然那個系列會從 /model 整個消失；\
             有現役型號的系列照舊只留現役"
        );
    }

    #[test]
    fn the_newest_previous_generation_wins_in_any_listing_order() {
        let payload = json!({"data":[
            {"id":"gpt-6-astra","description":"Previous generation model.","hidden":false},
            {"id":"gpt-6.2-sol","description":"Fast, go-to model.","hidden":false},
            {"id":"gpt-6.2-astra","description":"Previous generation model.","hidden":false}
        ]});
        assert_eq!(ids(&payload), vec!["gpt-6.2-sol", "gpt-6.2-astra"]);
    }

    #[test]
    fn a_legacy_model_stays_out_even_when_it_is_alone_in_its_family() {
        let payload = json!({"data":[
            {"id":"gpt-6.2-sol","description":"Fast, go-to model.","hidden":false},
            {"id":"gpt-6-astra","description":"Legacy model.","hidden":false}
        ]});
        assert_eq!(ids(&payload), vec!["gpt-6.2-sol"], "Legacy 是要淘汰的，不當替補");
    }

    #[test]
    fn the_family_is_the_id_without_its_version() {
        assert_eq!(codex_family("gpt-6.2-astra"), ("gpt-astra".to_string(), vec![6, 2]));
        assert_eq!(codex_family("gpt-6-astra"), ("gpt-astra".to_string(), vec![6]));
        assert_eq!(codex_family("gpt-5.3-codex-spark"), ("gpt-codex-spark".to_string(), vec![5, 3]));
        assert_eq!(codex_family("codex-auto-review"), ("codex-auto-review".to_string(), vec![]));
        assert_eq!(
            codex_family("gpt-4o-mini"),
            ("gpt-4o-mini".to_string(), vec![]),
            "只有整段都是數字和點才算版本號"
        );
    }

    #[test]
    fn older_counts_as_previous_generation() {
        let payload = json!({"data":[
            {"id":"gpt-6-astra","description":"Older generation frontier model.","hidden":false},
            {"id":"gpt-5.6-astra","description":"Older generation frontier model.","hidden":false}
        ]});
        assert_eq!(ids(&payload), vec!["gpt-6-astra"]);
    }

    #[test]
    fn garbage_yields_an_empty_list_not_a_panic() {
        assert!(from_codex_model_list(&json!({})).is_empty());
        assert!(from_codex_model_list(&json!({"data": "nope"})).is_empty());
        assert!(from_codex_model_list(&json!(null)).is_empty());
    }

    #[test]
    fn an_empty_answer_never_wipes_a_good_list() {
        record(Vendor::Codex, from_codex_model_list(&live_payload()));
        record(Vendor::Codex, Vec::new());
        assert_eq!(
            latest(Vendor::Codex).map(|v| v.len()),
            Some(2),
            "廠商回空的時候保留上一份，空選單比舊選單更糟"
        );
    }

    #[test]
    fn the_catalog_is_the_floor_when_nothing_was_fetched() {
        // claude 從來不會有 live list（走 alias），所以一定退回 catalog。
        let ids = ids_for(DispatcherKind::Claude);
        assert!(ids.contains(&"opus".to_string()), "{ids:?}");
        assert!(!ids.is_empty(), "選單永遠不能是空的");
    }

    #[test]
    fn a_live_list_wins_over_the_catalog() {
        record(Vendor::Codex, from_codex_model_list(&live_payload()));
        let ids = ids_for(DispatcherKind::CodexAppServer);
        assert!(ids.contains(&"gpt-5.6-luna".to_string()), "{ids:?}");
    }

    #[test]
    fn models_the_catalog_never_heard_of_are_reported() {
        // Its own payload, not the shared fixture: this test needs an id the
        // catalog will never contain, and the shared one is also counted by
        // two other tests. Leaning on a real id here (it was gpt-5.6-luna)
        // meant adding that model to the catalog in v0.0.130 broke a test
        // that has nothing to do with it.
        let payload = json!({"data":[
            {"id":"gpt-6-astra","displayName":"GPT-6-Astra","hidden":false},
            {"id":"gpt-9-not-a-real-model","displayName":"Imaginary","hidden":false}
        ]});
        record(Vendor::Codex, from_codex_model_list(&payload));
        let missing = missing_from_catalog(DispatcherKind::CodexAppServer);
        assert!(
            missing.contains(&"gpt-9-not-a-real-model".to_string()),
            "廠商有、清單沒有的要講出來，否則他會以為自己看到的就是全部：{missing:?}"
        );
        assert!(
            !missing.contains(&"gpt-6-astra".to_string()),
            "catalog 已經有的不算新"
        );
    }

    #[test]
    fn every_pickable_dispatcher_maps_to_a_vendor() {
        for k in crate::bot::model_admin::picker_dispatchers() {
            assert!(
                vendor_of(*k).is_some(),
                "{k:?} 會出現在 /model 選單，卻對應不到任何 vendor"
            );
        }
    }
}
