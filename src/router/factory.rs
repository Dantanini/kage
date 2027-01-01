//! Classifier construction follows the exhaustive vendor capability contract.
use super::selection::ClassifierChoice;
use super::{Classifier, ClaudeClassifier, CodexClassifier, GeminiClassifier};
use crate::bot::vendor::{ClassifierBackend, Vendor};
use crate::config::DispatcherKind;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Environment lookup; empty values count as unset.
type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

fn process_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

/// What `KAGE_CLASSIFIER` asks for. Unset, empty or `none` = off.
pub fn env_choice() -> anyhow::Result<ClassifierChoice> {
    choice_from_name(process_env("KAGE_CLASSIFIER").as_deref())
}

/// Parse a `KAGE_CLASSIFIER` value (the `DispatcherKind` spellings).
pub fn choice_from_name(name: Option<&str>) -> anyhow::Result<ClassifierChoice> {
    let name = name.unwrap_or("none");
    if name.is_empty() || name == "none" {
        return Ok(ClassifierChoice::Off);
    }
    let kind: DispatcherKind = serde_json::from_value(serde_json::Value::String(name.to_string()))
        .map_err(|_| anyhow::anyhow!("unknown KAGE_CLASSIFIER: {name}"))?;
    let vendor =
        Vendor::of(kind).ok_or_else(|| anyhow::anyhow!("unsupported classifier backend"))?;
    Ok(ClassifierChoice::Vendor(vendor))
}

/// One vendor's classifier with the environment overrides applied, before it
/// is type-erased — so "can this machine run it" reads the same paths the
/// classifier will actually spawn.
enum Configured {
    Claude(ClaudeClassifier),
    Codex(CodexClassifier),
    Gemini(GeminiClassifier),
}

/// The Claude CLI the classifier would spawn — `CLAUDE_BIN` (empty = unset),
/// else the classifier's default — for other tool-free Claude calls.
pub fn claude_binary() -> PathBuf {
    process_env("CLAUDE_BIN").map(PathBuf::from).unwrap_or_else(|| ClaudeClassifier::default().binary)
}

fn configure(vendor: Vendor, env: Env) -> anyhow::Result<Configured> {
    Ok(match vendor.classifier_backend() {
        ClassifierBackend::ClaudeCli => {
            let mut c = ClaudeClassifier::default();
            if let Some(v) = env("CLAUDE_BIN") {
                c.binary = v.into();
            }
            if let Some(v) = env("CLAUDE_CLASSIFIER_MODEL") {
                c.model = v;
            }
            Configured::Claude(c)
        }
        ClassifierBackend::CodexCli => {
            let mut c = CodexClassifier::new();
            if let Some(v) = env("CODEX_BIN") {
                c = c.with_binary(v);
            }
            if let Some(v) = env("CODEX_CLASSIFIER_MODEL") {
                c = c.with_model(v);
            }
            Configured::Codex(c)
        }
        ClassifierBackend::GeminiCli => {
            let mut c = GeminiClassifier::new();
            if let Some(v) = env("GEMINI_NODE_BIN") {
                c = c.with_node_bin(v);
            }
            if let Some(v) = env("GEMINI_SCRIPT") {
                c = c.with_script(v);
            }
            if let Some(v) = env("GEMINI_CLASSIFIER_MODEL") {
                c = c.with_model(v);
            }
            Configured::Gemini(c)
        }
        ClassifierBackend::NotApplicable(reason) => {
            anyhow::bail!("classifier unavailable: {reason}")
        }
    })
}

/// Build one vendor's classifier from the process environment.
pub fn build(vendor: Vendor) -> anyhow::Result<Arc<dyn Classifier>> {
    let classifier: Arc<dyn Classifier> = match configure(vendor, &process_env)? {
        Configured::Claude(c) => Arc::new(c),
        Configured::Codex(c) => Arc::new(c),
        Configured::Gemini(c) => Arc::new(c),
    };
    tracing::info!(backend = vendor.key(), "classifier enabled");
    Ok(classifier)
}

/// Whether this machine can run a vendor's classifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Availability {
    /// Everything it spawns is present.
    Ready,
    /// What is missing, in words the owner can act on.
    Missing(String),
}

/// [`availability_with`] against the real environment and `PATH`.
pub fn availability(vendor: Vendor) -> Availability {
    availability_with(vendor, &process_env, std::env::var_os("PATH").as_deref())
}

/// A vendor is available when everything its classifier spawns exists:
/// a bare program name is looked up on `path`, a program given with a
/// directory and any script file are checked as written. Presence only —
/// it does not prove the CLI is logged in.
pub fn availability_with(vendor: Vendor, env: Env, path: Option<&OsStr>) -> Availability {
    let (programs, files): (Vec<PathBuf>, Vec<PathBuf>) = match configure(vendor, env) {
        Err(e) => return Availability::Missing(e.to_string()),
        Ok(Configured::Claude(c)) => (vec![c.binary], Vec::new()),
        Ok(Configured::Codex(c)) => (vec![c.binary], Vec::new()),
        Ok(Configured::Gemini(c)) => (vec![c.node_bin], vec![c.script]),
    };
    let missing = programs
        .iter()
        .find(|p| !program_exists(p, path))
        .or_else(|| files.iter().find(|f| !f.is_file()));
    match missing {
        Some(p) => Availability::Missing(format!("找不到 {}", p.display())),
        None => Availability::Ready,
    }
}

fn program_exists(program: &Path, path: Option<&OsStr>) -> bool {
    if program.components().count() > 1 {
        return program.is_file();
    }
    path.is_some_and(|p| std::env::split_paths(p).any(|dir| dir.join(program).is_file()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn touch(path: &Path) {
        std::fs::write(path, "").unwrap();
    }
    fn probe(vendor: Vendor, vars: &[(&str, &str)], path: Option<&Path>) -> Availability {
        let vars: HashMap<String, String> =
            vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let env = move |k: &str| vars.get(k).cloned();
        availability_with(vendor, &env, path.map(|p| p.as_os_str()))
    }

    /// The real environment reader: a set variable comes back as written, an
    /// unset one is `None`. Read-only on purpose — tests share one process
    /// environment, so this one looks at `PATH` instead of setting anything.
    #[test]
    fn the_process_environment_is_read_as_is_and_unset_is_none() {
        let path = std::env::var("PATH").expect("the test runner has a PATH");
        assert!(!path.is_empty());
        assert_eq!(process_env("PATH"), Some(path));
        assert_eq!(process_env("KAGE_TEST_SURELY_UNSET_ROUTER_FACTORY"), None);
    }

    #[test]
    fn the_environment_name_selects_off_or_a_vendor() {
        assert_eq!(choice_from_name(None).unwrap(), ClassifierChoice::Off);
        assert_eq!(choice_from_name(Some("")).unwrap(), ClassifierChoice::Off);
        assert_eq!(choice_from_name(Some("none")).unwrap(), ClassifierChoice::Off);
        assert_eq!(
            choice_from_name(Some("claude")).unwrap(),
            ClassifierChoice::Vendor(Vendor::Claude)
        );
        assert_eq!(
            choice_from_name(Some("codex-app-server")).unwrap(),
            ClassifierChoice::Vendor(Vendor::Codex)
        );
        assert_eq!(
            choice_from_name(Some("gemini")).unwrap(),
            ClassifierChoice::Vendor(Vendor::Gemini)
        );
        let err = choice_from_name(Some("bogus")).unwrap_err().to_string();
        assert!(err.contains("unknown KAGE_CLASSIFIER: bogus"), "{err}");
    }

    #[test]
    fn every_vendor_with_a_backend_builds() {
        for v in Vendor::ALL {
            match v.classifier_backend() {
                ClassifierBackend::NotApplicable(_) => assert!(build(*v).is_err()),
                ClassifierBackend::ClaudeCli
                | ClassifierBackend::CodexCli
                | ClassifierBackend::GeminiCli => assert!(build(*v).is_ok(), "{v:?}"),
            }
        }
    }

    #[test]
    fn a_bare_program_name_is_available_only_when_it_is_on_the_path() {
        let bin = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        touch(&bin.path().join("claude"));
        assert_eq!(probe(Vendor::Claude, &[], Some(bin.path())), Availability::Ready);
        for missing in [
            probe(Vendor::Claude, &[], Some(empty.path())),
            probe(Vendor::Claude, &[], None),
            probe(Vendor::Codex, &[], Some(bin.path())),
        ] {
            assert!(matches!(missing, Availability::Missing(_)), "{missing:?}");
        }
    }

    #[test]
    fn a_missing_program_is_named_in_the_reason() {
        let empty = tempfile::tempdir().unwrap();
        match probe(Vendor::Codex, &[("CODEX_BIN", "/nowhere/codex")], Some(empty.path())) {
            Availability::Missing(why) => assert!(why.contains("/nowhere/codex"), "{why}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_configured_path_is_checked_as_written_not_on_the_path() {
        let bin = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        // `codex` is on PATH, but the configured binary points somewhere empty.
        touch(&bin.path().join("codex"));
        let configured = elsewhere.path().join("codex");
        let vars = [("CODEX_BIN", configured.to_str().unwrap())];
        assert!(matches!(
            probe(Vendor::Codex, &vars, Some(bin.path())),
            Availability::Missing(_)
        ));
        touch(&configured);
        assert_eq!(probe(Vendor::Codex, &vars, None), Availability::Ready);
    }

    #[test]
    fn gemini_needs_both_node_and_its_script() {
        let bin = tempfile::tempdir().unwrap();
        let lib = tempfile::tempdir().unwrap();
        let script = lib.path().join("gemini.js");
        let vars = [("GEMINI_SCRIPT", script.to_str().unwrap())];
        // Neither.
        assert!(matches!(probe(Vendor::Gemini, &vars, Some(bin.path())), Availability::Missing(_)));
        // Script only.
        touch(&script);
        assert!(matches!(probe(Vendor::Gemini, &vars, Some(bin.path())), Availability::Missing(_)));
        // Both.
        touch(&bin.path().join("node"));
        assert_eq!(probe(Vendor::Gemini, &vars, Some(bin.path())), Availability::Ready);
        // Node only.
        std::fs::remove_file(&script).unwrap();
        match probe(Vendor::Gemini, &vars, Some(bin.path())) {
            Availability::Missing(why) => assert!(why.contains("gemini.js"), "{why}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_directory_with_the_right_name_is_not_a_program() {
        let bin = tempfile::tempdir().unwrap();
        std::fs::create_dir(bin.path().join("claude")).unwrap();
        assert!(matches!(
            probe(Vendor::Claude, &[], Some(bin.path())),
            Availability::Missing(_)
        ));
    }
}
