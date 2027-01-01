
use super::schema::ToolKind;

/// Programs that run a script or module named by their next word, by the name
/// without its version (`python3.11` and `pypy3` are `python` and `pypy`). The
/// kind is "interpreter + script" — never the interpreter alone, which would
/// cover every script and every `-c` one-liner.
const INTERPRETERS: [&str; 14] = [
    "bash", "sh", "zsh", "dash", "ksh", "python", "pypy", "node", "nodejs", "ruby", "perl",
    "php", "lua", "Rscript",
];

/// Interpreters whose `-m <module>` names what runs.
const MODULE_RUNNERS: [&str; 2] = ["python", "pypy"];

/// Programs that are a family of sub-commands. The kind is "program +
/// sub-command" (`git push`, `gh pr`); without a recognisable sub-command
/// there is no kind, because the bare name would cover the whole family.
const SUBCOMMAND_TOOLS: [&str; 16] = [
    "git", "gh", "cargo", "npm", "pnpm", "yarn", "pip", "pip3", "uv", "systemctl", "apt",
    "apt-get", "brew", "go", "rustup", "tailscale",
];

/// Sub-commands whose real action is the command that follows them
/// (`uv run …`, `docker exec …`, `pnpm dlx …`). No kind.
const RUNNER_SUBCOMMANDS: [&str; 6] = ["run", "exec", "dlx", "x", "shell", "debug"];

const PLAIN_TOOLS: [&str; 35] = [
    "ls", "cat", "head", "tail", "wc", "grep", "egrep", "fgrep", "cut", "tr", "diff", "cmp",
    "stat", "du", "df", "pwd", "echo", "printf", "date", "which", "basename", "dirname",
    "realpath", "readlink", "mkdir", "touch", "jq", "nl", "tac", "column", "md5sum",
    "sha256sum", "ps", "free", "uptime",
];

/// `python3.11` → `python`, `node18` → `node`: the program name without a
/// trailing version, so a versioned interpreter is recognised as one.
fn without_version(base: &str) -> &str {
    base.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.' || c == '-')
}

/// A word made only of characters that cannot change what the shell runs:
/// no quotes, backslash, `=`, `$`, glob or brace characters.
fn is_plain_word(tok: &str) -> bool {
    !tok.is_empty()
        && tok
            .chars()
            .all(|c| c.is_alphanumeric() || "_-./+:@,%".contains(c))
}

/// `[a-z][a-z0-9-]*` — what a sub-command looks like.
fn is_subcommand_word(tok: &str) -> bool {
    let mut chars = tok.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// A python module name for `-m`: letters, digits, `_` and `.`.
fn is_module_word(tok: &str) -> bool {
    !tok.is_empty()
        && tok
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
}

/// The kind of a shell command line, or `None` when it has none.
///
/// `command` is what the vendor sent: either a bare command or a
/// `bash -lc '…'` wrapper around one. The returned string is always a
/// word-prefix of the (unwrapped) command, so the rule stored under it is
/// guaranteed to match the very command it was derived from.
pub(crate) fn shell_kind(command: &str) -> Option<String> {
    let unwrapped = crate::bot::approval::unwrap_shell_command(command.trim());
    let inner = unwrapped.as_deref().unwrap_or(command).trim();
    // Only one plain command has a kind. A chain, a pipe, a redirect or a
    // substitution is several actions; no single prefix describes it.
    if !crate::bot::approval::is_single_simple_command(inner) {
        return None;
    }
    let tokens: Vec<&str> = inner.split_whitespace().collect();
    let program = *tokens.first()?;
    if !is_plain_word(program) || program.starts_with('-') {
        return None;
    }
    let base = program.rsplit('/').next().unwrap_or(program);
    let stem = without_version(base);

    let key = if INTERPRETERS.contains(&stem) {
        let second = *tokens.get(1)?;
        if second.starts_with('-') {
            // `python3 -m py_compile` names what runs; `-c '<code>'`, `-e`,
            // `-lc` and every other flag do not.
            let module = *tokens.get(2)?;
            if !(MODULE_RUNNERS.contains(&stem) && second == "-m" && is_module_word(module)) {
                return None;
            }
            format!("{program} -m {module}")
        } else if is_plain_word(second) {
            format!("{program} {second}")
        } else {
            return None;
        }
    } else if SUBCOMMAND_TOOLS.contains(&base) {
        let sub = *tokens.get(1)?;
        if !is_subcommand_word(sub) || RUNNER_SUBCOMMANDS.contains(&sub) {
            return None;
        }
        format!("{program} {sub}")
    } else if PLAIN_TOOLS.contains(&base) {
        program.to_string()
    } else {
        // Not a program this module knows. It may run code or other
        // commands; the exact string is all that is remembered.
        return None;
    };

    // The promise on the card is "commands starting with <key>". If odd
    // spacing means this very command does not start with it, there is no
    // honest kind to offer.
    let covers = inner == key
        || inner
            .strip_prefix(key.as_str())
            .is_some_and(|rest| rest.starts_with(' '));
    covers.then_some(key)
}

/// [`shell_kind`] for a tool request; `None` for anything that is not a shell
/// command (paths, domains and vendor tools are already their own kind).
pub(crate) fn kind_of(tool: &ToolKind) -> Option<String> {
    match tool {
        ToolKind::Shell { pattern } => shell_kind(pattern),
        ToolKind::FileRead { .. }
        | ToolKind::FileWrite { .. }
        | ToolKind::WebSearch { .. }
        | ToolKind::Other { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kind_of_each_command_shape() {
        let cases: &[(&str, Option<&str>)] = &[
            // The command that asked twelve times in one day.
            (
                "/bin/bash -lc 'bash scripts/run_detached.sh example-task-a python3 memory/測試/a/run.py'",
                Some("bash scripts/run_detached.sh"),
            ),
            (
                "/bin/bash -lc 'bash scripts/run_detached.sh --status example-task-a'",
                Some("bash scripts/run_detached.sh"),
            ),
            ("bash -lc \"python3 memory/tools/run.py --fast\"", Some("python3 memory/tools/run.py")),
            ("/bin/bash -lc 'python3 -m py_compile a.py b.py'", Some("python3 -m py_compile")),
            ("node build.js", Some("node build.js")),
            // Sub-command families.
            ("git push origin main", Some("git push")),
            ("/bin/bash -lc 'gh pr view 375'", Some("gh pr")),
            ("/usr/bin/git status", Some("/usr/bin/git status")),
            // Everything else: the program name.
            ("/bin/bash -lc 'grep -n approval src'", Some("grep")),
            ("mkdir -p memory/out", Some("mkdir")),
            ("ls", Some("ls")),
            // The wrapper is opened first: the kind is the inner command's.
            ("bash -c 'echo hi'", Some("echo")),
            // --- no kind ---
            // Inline code: the prefix says nothing about what runs.
            ("/bin/bash -lc 'python3 -c \"import os\"'", None),
            ("sh -c ls", None),
            ("bash -x scripts/x.sh", None),
            ("python3", None),
            ("python3 -m", None),
            ("ruby -m py_compile", None),
            ("python3 -m 'py_compile'", None),
            // A family name without a sub-command would cover the whole family.
            ("git", None),
            ("git -C /elsewhere push", None),
            ("git --version", None),
            // Wrappers that run whatever follows.
            ("sudo systemctl restart kage", None),
            ("env FOO=1 bash x.sh", None),
            ("/bin/bash -lc 'timeout 5 bash scripts/x.sh'", None),
            ("nohup bash scripts/x.sh", None),
            ("xargs rm", None),
            ("npx cowsay hi", None),
            // Too much to hand over by name.
            ("rm -rf build", None),
            ("/bin/rm -rf build", None),
            ("kill 123", None),
            // Compound, piped, redirected, substituted.
            ("/bin/bash -lc 'bash scripts/run_detached.sh a; rm -rf ~'", None),
            ("bash scripts/x.sh && bash scripts/y.sh", None),
            ("bash scripts/x.sh --stop a\nbash scripts/x.sh --status a", None),
            ("ls | wc -l", None),
            ("echo hi > out.txt", None),
            ("bash scripts/x.sh $(whoami)", None),
            // Words the shell would rewrite.
            ("FOO=1 bash scripts/x.sh", None),
            ("bash \"scripts/x.sh\" a", None),
            ("bash scripts/*.sh", None),
            ("bash $HOME/x.sh", None),
            ("'rg' foo", None),
            // A wrapper this module cannot open is not guessed at.
            ("/bin/bash -lc 'rg -n '\"'\"'a!'\"'\"' src'", None),
            ("zsh -lc 'ls'", None),
            // A program that only calls itself bash is not opened either.
            ("/tmp/bash -lc 'ls'", None),
            ("./bash -lc 'bash scripts/x.sh a'", None),
            // Unparseable or empty.
            ("bash 'unterminated", None),
            ("", None),
            ("   ", None),
            // Spacing that would make the promise untrue for this very command.
            ("bash  scripts/x.sh a", None),
            // A versioned interpreter is still an interpreter: the kind is
            // the script, never the bare name (review of #376: `python3.11`
            // was stored as a whole-program rule and covered `-c <code>`).
            ("python3.11 tools/report.py --fast", Some("python3.11 tools/report.py")),
            ("pypy3 tools/x.py a", Some("pypy3 tools/x.py")),
            ("python3.11 -m py_compile a.py", Some("python3.11 -m py_compile")),
            ("python3.11 -c 'import shutil'", None),
            ("python3.11", None),
            ("node18 -e 1", None),
            // A program this module does not know has no kind — it may be an
            // interpreter, or run whatever follows.
            ("julia report.jl", None),
            ("deno run x.ts", None),
            ("somebin arg", None),
            ("find . -name x", None),
            ("rg --pre ./x.sh needle", None),
            ("sort -u a.txt", None),
            ("sed -n 1,5p a.txt", None),
            // Sub-commands that run something else.
            ("uv run pytest", None),
            ("docker exec box sh", None),
            ("docker ps", None),
            ("cp a b", None),
            ("ffmpeg -i a.mp3 b.wav", None),
            ("ffprobe -show_format a.mp4", None),
            ("file a.bin", None),
            ("npm run build", None),
            ("cargo run", None),
            ("pnpm dlx cowsay", None),
            // A double-quoted wrapper: the outer shell rewrites it first.
            // Escaped substitution reaches the inner shell alive.
            ("bash -lc \"printf '%s' \\`printf INJECTED\\`\"", None),
            ("bash -lc \"printf \\$(id)\"", None),
            // Unescaped `$` is expanded by the outer shell; what runs is unknown.
            ("bash -lc \"ls $HOME\"", None),
            ("bash -lc \"ls `pwd`\"", None),
            // Escaped quotes are fine.
            ("bash -lc \"grep -n \\\"a b\\\" src\"", Some("grep")),
        ];
        for (command, want) in cases {
            assert_eq!(
                shell_kind(command).as_deref(),
                *want,
                "command: {command:?}"
            );
        }
    }

    /// The program word itself must be plain. A listed name at the end of a
    /// path the shell would rewrite (`$HOME/bin/ls`, `~/bin/git`) is not that
    /// program: what runs depends on a value this module never sees.
    /// cargo-mutants (#376, shard 1) turned the `||` in that check into `&&`
    /// and nothing went red.
    #[test]
    fn a_program_path_the_shell_would_rewrite_has_no_kind() {
        for command in [
            "$HOME/bin/ls -l",
            "~/bin/git push origin main",
            "*/python3 tools/x.py",
            "$DIR/bash scripts/x.sh a",
            "/bin/bash -lc '$HOME/bin/cat notes.txt'",
            // A leading dash is an option, not a program.
            "-/ls -l",
        ] {
            assert_eq!(shell_kind(command), None, "command: {command:?}");
        }
        // The same names behind a plain path keep their kind.
        assert_eq!(shell_kind("/usr/bin/ls -l").as_deref(), Some("/usr/bin/ls"));
        assert_eq!(shell_kind("./bin/git push origin").as_deref(), Some("./bin/git push"));
    }

    /// Every list entry is honoured — a typo in a constant must not silently
    /// drop a kind or widen one.
    #[test]
    fn every_listed_program_is_treated_as_listed() {
        for p in INTERPRETERS {
            assert_eq!(
                shell_kind(&format!("{p} tools/x arg")).as_deref(),
                Some(format!("{p} tools/x").as_str()),
                "interpreter {p}"
            );
            assert_eq!(
                shell_kind(&format!("/usr/bin/{p}3.11 tools/x arg")).as_deref(),
                Some(format!("/usr/bin/{p}3.11 tools/x").as_str()),
                "versioned interpreter {p}"
            );
            assert_eq!(shell_kind(&format!("{p} -c code")), None, "inline {p}");
            assert_eq!(shell_kind(&format!("{p}3.11 -c code")), None, "inline versioned {p}");
            assert_eq!(shell_kind(p), None, "interpreter alone {p}");
            let module = shell_kind(&format!("{p} -m some.module arg"));
            if MODULE_RUNNERS.contains(&p) {
                assert_eq!(module, Some(format!("{p} -m some.module")), "module {p}");
            } else {
                assert_eq!(module, None, "module {p}");
            }
        }
        for p in MODULE_RUNNERS {
            assert!(INTERPRETERS.contains(&p), "{p} must also be an interpreter");
        }
        for p in SUBCOMMAND_TOOLS {
            assert_eq!(
                shell_kind(&format!("{p} sub-cmd arg")).as_deref(),
                Some(format!("{p} sub-cmd").as_str()),
                "family {p}"
            );
            assert_eq!(shell_kind(&format!("{p} --flag")), None, "family flag {p}");
            assert_eq!(shell_kind(p), None, "family alone {p}");
            for sub in RUNNER_SUBCOMMANDS {
                assert_eq!(shell_kind(&format!("{p} {sub} thing")), None, "{p} {sub}");
            }
        }
        for p in PLAIN_TOOLS {
            assert_eq!(shell_kind(&format!("{p} a b")).as_deref(), Some(p), "plain {p}");
            assert_eq!(
                shell_kind(&format!("/usr/bin/{p} a")).as_deref(),
                Some(format!("/usr/bin/{p}").as_str()),
                "plain with path {p}"
            );
            // A name that merely starts like a listed tool is not that tool.
            assert_eq!(shell_kind(&format!("{p}x a b")), None, "look-alike {p}x");
        }
    }

    /// The lists must not overlap: a program on two of them would get
    /// whichever branch comes first, silently.
    #[test]
    fn no_program_is_on_two_lists() {
        for p in PLAIN_TOOLS {
            assert!(!INTERPRETERS.contains(&without_version(p)), "{p}");
            assert!(!SUBCOMMAND_TOOLS.contains(&p), "{p}");
        }
        for p in SUBCOMMAND_TOOLS {
            assert!(!INTERPRETERS.contains(&without_version(p)), "{p}");
        }
    }

    #[test]
    fn the_version_is_dropped_only_from_the_end() {
        for (name, want) in [
            ("python3.11", "python"),
            ("python3", "python"),
            ("pypy3", "pypy"),
            ("node18", "node"),
            ("bash-5.2", "bash"),
            ("perl5.36.0", "perl"),
            ("sh", "sh"),
            ("7z", "7z"),
            ("2to3", "2to"),
            ("", ""),
        ] {
            assert_eq!(without_version(name), want, "{name}");
        }
    }

    /// The kind is always a word-prefix of the command it came from, so the
    /// stored rule matches that command. Checked over the whole table above
    /// would be circular; this states the property on fresh inputs.
    #[test]
    fn a_kind_is_always_a_word_prefix_of_its_command() {
        for command in [
            "bash scripts/run_detached.sh job-1 python3 x.py",
            "python3 -m py_compile a.py",
            "git commit -m msg",
            "grep needle",
            "mkdir",
        ] {
            let kind = shell_kind(command).expect(command);
            assert!(
                command == kind || command.starts_with(&format!("{kind} ")),
                "{kind:?} is not a word-prefix of {command:?}"
            );
        }
    }

    #[test]
    fn only_shell_requests_have_a_kind() {
        assert_eq!(
            kind_of(&ToolKind::Shell { pattern: "git push".into() }).as_deref(),
            Some("git push")
        );
        assert_eq!(kind_of(&ToolKind::FileRead { path: "git push".into() }), None);
        assert_eq!(kind_of(&ToolKind::FileWrite { path: "git push".into() }), None);
        assert_eq!(kind_of(&ToolKind::WebSearch { domain: "git push".into() }), None);
        assert_eq!(
            kind_of(&ToolKind::Other { subkind: "x".into(), detail: "git push".into() }),
            None
        );
    }
}
