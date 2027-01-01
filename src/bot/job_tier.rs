
use serde::{Deserialize, Serialize};

use crate::bot::vendor::{TierEffort, Vendor};
use crate::config::DispatcherKind;

/// How heavy a scheduled job is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobTier {
    /// 輕 — routine checks, short replies.
    #[serde(alias = "輕")]
    Light,
    /// 中 — the model of the agent's conversation at balanced effort.
    #[serde(alias = "中")]
    Normal,
    /// 重 — the model of the agent's conversation at maximum effort.
    #[serde(alias = "重")]
    Heavy,
}

impl JobTier {
    /// Every tier, lightest first.
    pub const ALL: &'static [JobTier] = &[JobTier::Light, JobTier::Normal, JobTier::Heavy];

    /// Read a tier as written in a marker or yaml: `輕`／`中`／`重`, or
    /// `light`／`normal`／`heavy` (any case). Anything else → `None`, which
    /// the caller must report rather than silently treat as "no tier".
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "輕" | "light" => Some(Self::Light),
            "中" | "normal" => Some(Self::Normal),
            "重" | "heavy" => Some(Self::Heavy),
            _ => None,
        }
    }

    /// The Chinese name shown to the family and to agents.
    pub fn label(self) -> &'static str {
        match self {
            Self::Light => "輕",
            Self::Normal => "中",
            Self::Heavy => "重",
        }
    }

    /// The spelling used in config.yaml and schedule.yaml.
    pub fn key(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Normal => "normal",
            Self::Heavy => "heavy",
        }
    }
}

/// Written where a model id goes: the model the agent is on in its
/// conversation (its `/model` choice, else its config), read when the job
/// fires.
pub const SAME: &str = "same";

/// Is this model field [`SAME`]? The Chinese spelling is read too.
pub fn is_same(raw: &str) -> bool {
    let raw = raw.trim();
    raw.eq_ignore_ascii_case(SAME) || raw == "跟對話一樣"
}

/// What a `dispatcher` + `model` pair written on a job (or on a pipeline
/// stage) asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnModel<'a> {
    /// Nothing, or only half of the pair: the tier decides, and without one
    /// the agent's own model runs.
    Unset,
    /// `model: same`: the agent's own model, whatever the tier is set to. A
    /// `dispatcher` beside it means nothing.
    Same,
    /// This model on this dispatcher.
    Pinned(DispatcherKind, &'a str),
}

/// Read the pair. Every place that acts on the two fields goes through here,
/// so none of them hands the word `same` to a vendor as a model id.
pub fn own_model(dispatcher: Option<DispatcherKind>, model: Option<&str>) -> OwnModel<'_> {
    match (dispatcher, model) {
        (_, Some(m)) if is_same(m) => OwnModel::Same,
        (Some(kind), Some(m)) => OwnModel::Pinned(kind, m),
        (Some(_), None) | (None, Some(_)) | (None, None) => OwnModel::Unset,
    }
}

/// `schedule_tiers:` in config.yaml — what 輕／中／重 mean on this
/// installation, per vendor. Whatever is not written keeps the built-in value
/// of [`Vendor::tier_plan`].
///
/// Keyed by vendor, not by dispatcher kind: `codex` covers both ways kage
/// talks to codex. A misspelt vendor, tier or field is an error when the
/// config is loaded, and so is a tier written twice.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TierSettings {
    /// For agents on claude.
    pub claude: VendorTiers,
    /// For agents on codex, the CLI and the app-server alike.
    pub codex: VendorTiers,
    /// For agents on gemini.
    pub gemini: VendorTiers,
}

/// One vendor's tiers in [`TierSettings`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VendorTiers {
    /// 輕.
    #[serde(alias = "輕")]
    pub light: TierSetting,
    /// 中.
    #[serde(alias = "中")]
    pub normal: TierSetting,
    /// 重.
    #[serde(alias = "重")]
    pub heavy: TierSetting,
}

/// One tier in [`TierSettings`]; either field may stand alone.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TierSetting {
    /// A model of this vendor, `latest`, or [`SAME`].
    pub model: Option<String>,
    /// 1..=5.
    pub effort: Option<u8>,
}

impl TierSettings {
    /// What is written for this vendor's tier.
    pub fn get(&self, vendor: Vendor, tier: JobTier) -> &TierSetting {
        let tiers = match vendor {
            Vendor::Claude => &self.claude,
            Vendor::Codex => &self.codex,
            Vendor::Gemini => &self.gemini,
        };
        match tier {
            JobTier::Light => &tiers.light,
            JobTier::Normal => &tiers.normal,
            JobTier::Heavy => &tiers.heavy,
        }
    }

    /// Everything written here that could not work, as `(key, reason)`. Asked
    /// when the config is loaded, so a mistake is named then and not by a job
    /// failing at night.
    pub fn problems(&self) -> Vec<(String, String)> {
        let mut found = Vec::new();
        for kind in DispatcherKind::ALL {
            let Some(vendor) = Vendor::of(*kind) else { continue };
            for tier in JobTier::ALL {
                let TierSetting { model, effort } = self.get(vendor, *tier);
                let key = format!("{}.{}", vendor.key(), tier.key());
                if let Some(Err(why)) = model.as_deref().map(|id| vendor.check_model_id(id)) {
                    found.push((format!("{key}.model"), why));
                }
                let Some(effort) = effort else { continue };
                match Vendor::tier_plan(*kind, *tier, &TierSettings::default()).effort {
                    TierEffort::NotApplicable(why) => found.push((format!("{key}.effort"), why.to_string())),
                    TierEffort::Level(_) if crate::bot::effort::EffortLevel::from_u8(*effort).is_none() => {
                        found.push((format!("{key}.effort"), format!("{effort} is not one of 1..=5")));
                    }
                    TierEffort::Level(_) => {}
                }
            }
        }
        // Two dispatcher kinds can share a vendor, and so its settings.
        let mut seen = std::collections::HashSet::new();
        found.retain(|problem| seen.insert(problem.clone()));
        found
    }
}

/// The lines about `tier` and `model: same` in the field list the `/job` turn
/// gets, with how to pick between the ways of naming a model.
pub fn yaml_field_help() -> String {
    format!(
        "- `tier`（選填）：這個 job 多重。`{light}`＝較快較省的模型、低強度；`{normal}`＝跟對話同一個模型、一般強度；\
         `{heavy}`＝跟對話同一個模型、最高強度。這是預設，每一級用哪個模型與強度可以在 config.yaml 的 \
         `schedule_tiers` 改（要重啟）。換廠商時會自動跟著換。只對用 `prompt` 的 job 有效\n\
         - `model: {SAME}`（選填，不用填 dispatcher）：固定用這個 agent 跟人對話時的模型，不管 `tier` 被設成什麼；\
         `/model` 換了就跟著換\n\
         - 怎麼選：沒提到模型 → 都不寫（跟對話同一個模型、一般強度）；「輕一點」「重一點」→ `tier`；\
         「跟對話一樣」→ `model: {SAME}`；點名某個模型 → `dispatcher`＋`model`。\
         `dispatcher`＋`model` 和 `effort` 都比 `tier` 優先",
        light = JobTier::Light.label(),
        normal = JobTier::Normal.label(),
        heavy = JobTier::Heavy.label(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_spelling_owner_listed_is_read() {
        for (raw, want) in [
            ("輕", JobTier::Light),
            ("中", JobTier::Normal),
            ("重", JobTier::Heavy),
            ("light", JobTier::Light),
            ("Normal", JobTier::Normal),
            (" HEAVY ", JobTier::Heavy),
        ] {
            assert_eq!(JobTier::parse(raw), Some(want), "{raw:?}");
        }
        assert_eq!(JobTier::parse("超重"), None);
        assert_eq!(JobTier::parse(""), None);
    }

    #[test]
    fn yaml_round_trips_and_accepts_the_chinese_names() {
        for t in JobTier::ALL {
            let s = serde_yaml::to_string(t).unwrap();
            let back: JobTier = serde_yaml::from_str(&s).unwrap();
            assert_eq!(back, *t);
        }
        let heavy: JobTier = serde_yaml::from_str("重").unwrap();
        assert_eq!(heavy, JobTier::Heavy);
    }

    #[test]
    fn label_key_and_parse_agree() {
        for t in JobTier::ALL {
            assert_eq!(JobTier::parse(t.label()), Some(*t));
            assert_eq!(JobTier::parse(t.key()), Some(*t));
        }
    }

    #[test]
    fn same_stands_alone_and_a_model_needs_its_dispatcher() {
        let claude = Some(DispatcherKind::Claude);
        for (dispatcher, model, want) in [
            (None, None, OwnModel::Unset),
            (claude, None, OwnModel::Unset),
            (None, Some("opus"), OwnModel::Unset),
            (claude, Some("opus"), OwnModel::Pinned(DispatcherKind::Claude, "opus")),
            (None, Some("same"), OwnModel::Same),
            (claude, Some("same"), OwnModel::Same),
            (None, Some(" SAME "), OwnModel::Same),
            (None, Some("跟對話一樣"), OwnModel::Same),
        ] {
            assert_eq!(own_model(dispatcher, model), want, "{dispatcher:?} {model:?}");
        }
    }

    fn read(yaml: &str) -> Result<TierSettings, String> {
        serde_yaml::from_str(yaml).map_err(|e| e.to_string())
    }

    #[test]
    fn the_settings_are_read_in_both_spellings_of_a_tier() {
        let english = read("claude:\n  light: { model: same }\n  normal: { effort: 4 }\n  heavy: { model: opus, effort: 5 }\n").unwrap();
        let chinese = read("claude:\n  輕: { model: same }\n  中: { effort: 4 }\n  重: { model: opus, effort: 5 }\n").unwrap();
        assert_eq!(english, chinese);
        let set = |model: Option<&str>, effort| TierSetting { model: model.map(str::to_string), effort };
        assert_eq!(english.get(Vendor::Claude, JobTier::Light), &set(Some("same"), None));
        assert_eq!(english.get(Vendor::Claude, JobTier::Normal), &set(None, Some(4)));
        assert_eq!(english.get(Vendor::Claude, JobTier::Heavy), &set(Some("opus"), Some(5)));
        assert_eq!(english.get(Vendor::Codex, JobTier::Heavy), &TierSetting::default());
        assert!(english.problems().is_empty());
        assert!(TierSettings::default().problems().is_empty());
    }

    #[test]
    fn every_vendor_reads_its_own_section() {
        for vendor in Vendor::ALL {
            let settings = read(&format!("{}:\n  heavy: {{ model: latest }}\n", vendor.key())).unwrap();
            for other in Vendor::ALL {
                let model = settings.get(*other, JobTier::Heavy).model.as_deref();
                assert_eq!(model, (other == vendor).then_some("latest"), "{vendor:?} read by {other:?}");
            }
        }
    }

    /// A key nobody reads would look like a setting and change nothing.
    #[test]
    fn a_misspelt_or_repeated_key_is_an_error() {
        for (yaml, says) in [
            ("cloude:\n  heavy: { model: opus }\n", "cloude"),
            ("codex-app-server:\n  heavy: { effort: 4 }\n", "codex-app-server"),
            ("claude:\n  heavey: { model: opus }\n", "heavey"),
            ("claude:\n  heavy: { modle: opus }\n", "modle"),
            ("claude:\n  heavy: { effort: max }\n", "effort"),
            ("claude:\n  heavy: { model: opus }\n  重: { model: fable }\n", "duplicate"),
        ] {
            let why = read(yaml).unwrap_err();
            assert!(why.contains(says), "{yaml}: {why}");
        }
    }

    #[test]
    fn what_could_not_work_is_named_with_its_key() {
        let settings = read(
            "claude:\n  heavy: { model: gpt-6-astra, effort: 6 }\n\
             codex:\n  light: { model: sonnet }\n  normal: { effort: 0 }\n\
             gemini:\n  heavy: { effort: 5 }\n",
        )
        .unwrap();
        let problems = settings.problems();
        let keys: Vec<&str> = problems.iter().map(|(key, _)| key.as_str()).collect();
        // Codex has two dispatcher kinds and one section: each once.
        assert_eq!(
            keys,
            ["claude.heavy.model", "claude.heavy.effort", "codex.light.model", "codex.normal.effort", "gemini.heavy.effort"]
        );
        assert!(problems.iter().all(|(_, why)| !why.is_empty()));
        assert!(problems[0].1.contains("gpt-6-astra") && problems[0].1.contains("claude"), "{problems:?}");
        assert!(problems[1].1.contains("1..=5"), "{problems:?}");
        assert!(problems[4].1.contains("gemini"), "the vendor's own reason: {problems:?}");
    }

    /// The three ways of choosing in the `/job` field list, each read back as
    /// the schedule would.
    #[test]
    fn what_the_job_turn_is_taught_is_what_the_schedule_reads() {
        let help = yaml_field_help();
        let job = |field: &str| {
            serde_yaml::from_str::<crate::cron::CronJob>(&format!(
                "name: j\nschedule: !daily_at \"08:00\"\nagent: a\nprompt: p\n{field}\n"
            ))
            .unwrap()
        };
        assert!(help.contains("- `tier`（選填）"), "{help}");
        for tier in JobTier::ALL {
            assert!(help.contains(&format!("`{}`＝", tier.label())), "{help}");
            assert_eq!(job(&format!("tier: {}", tier.label())).tier, Some(*tier));
        }
        assert!(help.contains("- `model: same`（選填，不用填 dispatcher）"), "{help}");
        assert_eq!(job("model: same").own_model(), OwnModel::Same);
        assert!(help.contains("`schedule_tiers`"), "where the table is changed: {help}");
    }

    /// Call site: the turn that writes schedule.yaml is told about the fields,
    /// and only offered dispatchers that exist.
    #[test]
    fn the_job_turn_is_told_how_to_choose() {
        let src = include_str!("teloxide_runner.rs");
        let code: String = src[..src.find(&["#[cfg", "(test)]"].concat()).unwrap()]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .map(|l| format!("{l}\n"))
            .collect();
        let turn = &code[code.find("async fn run_job_turn(").expect("the /job turn")..];
        let turn = &turn[..turn.find("\n}\n").unwrap()];
        let fields = turn.find("## YAML 欄位說明").expect("field list");
        let slot = turn.find(&["{tier_", "field}"].concat()).expect("the field list has no tier line");
        let list_ends = turn.find("## pipeline（選填）").unwrap();
        assert!(fields < slot && slot < list_ends, "in the field list");
        assert!(turn.contains(&["tier_field = crate::bot::job_tier::", "yaml_field_help(),"].concat()));

        let line = &turn[turn.find("- `dispatcher`（選填）").unwrap()..];
        let line = &line[..line.find("- `model`").unwrap()];
        let offered: Vec<&str> = line.split('`').skip(3).step_by(2).collect();
        let real: Vec<&str> = DispatcherKind::ALL.iter().map(|k| Vendor::kind_label(*k)).collect();
        assert_eq!(offered, real, "{line}");
    }
}
