//! Merge lock: what an agent may not do on its own to a branch that pull
//! requests merge into.
//!
//! Merging a pull request, and pushing straight to such a branch, are left to
//! a person. This module is the one place that says which commands those are
//! ([`shapes`]). Everything that keeps an agent from them reads this list:
//!
//! - a CLI that takes deny rules for its shell tool is started with
//!   [`deny_rules_for_bash_tool`];
//! - kage's own approval gate asks [`controlled_in`] before anything else;
//! - every agent is told the rule in its fixed context ([`instructions`]).
//!
//! Which of these a dispatcher kind gets — or that it gets none — is answered
//! by [`Vendor::merge_lock`](crate::bot::vendor::Vendor::merge_lock).
//!
//! The list is command *text*. It stops the ordinary way of writing these
//! commands; it is not a boundary around `gh` or `git`. A script that merges,
//! a direct HTTP call, a push that names no branch, a program run by its full
//! path, or a request read from a file written earlier is not on it. There is
//! no setting that turns the list off.

use std::sync::OnceLock;

use crate::permissions::ToolKind;

/// What kind of action a command was recognised as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Controlled {
    /// Merging a pull request: the CLI, the REST or GraphQL call, auto-merge.
    Merge,
    /// Pushing straight to a branch pull requests merge into.
    Push,
}

/// One entry of the list: a command with `*` for the parts that vary.
///
/// `*` stands for any text, spaces included; the rest is literal and the
/// shape covers one whole simple command. A lone ` *` at the end also covers
/// the bare command. This is the notation of the deny rules handed to a CLI,
/// so the same string is what kage matches and what the CLI matches. A shape
/// is written without quotes and is compared with the command's quotes
/// removed, since `"HEAD:develop"` and `HEAD:develop` run the same thing.
///
/// `{w}` ([`ONE_WORD`]) stands for exactly one word — the value of an option,
/// set off by a space or `=` or written right against it. A command
/// substitution is one word however many spaces it holds; one that is never
/// closed is read as `*`. Deny rules have no
/// such notation, so a CLI is handed `*` in its place and its rule is wider
/// there than what kage itself matches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shape {
    pub what: Controlled,
    pub glob: String,
}

/// The GraphQL mutations that merge a pull request, now or once its checks
/// pass. Each is on the list written anywhere in a `gh api` command.
const MERGE_MUTATIONS: [&str; 2] = ["mergePullRequest", "enablePullRequestAutoMerge"];

/// Ways a pull request gets merged from a shell: the CLI command (which also
/// turns on auto-merge) with the repository named after it or before it, and
/// the REST call. The GraphQL mutations are [`MERGE_MUTATIONS`].
///
/// The REST call merges only when a method is named (`-X PUT`, `--method=put`,
/// before or after the path). Without one the same path is a query — has this
/// pull request been merged? — and is left alone. A shape cannot tell one
/// method from another without also catching file names that contain its
/// letters, so naming any method on this path is on the list. The long
/// option is listed here; the short one in [`REST_MERGE_WITH_METHOD`].
///
/// With the repository named before the subcommand, the subcommand must be
/// the very next word: `gh pr -R example/project create --title "fix merge
/// conflicts"` only mentions the word.
const MERGE_SHAPES: [&str; 8] = [
    "gh pr merge *",
    "gh pr -R{w} merge *",
    "gh pr --repo{w} merge *",
    "gh -R{w} pr merge *",
    "gh --repo{w} pr merge *",
    "gh api *--method*pulls/*/merge",
    "gh api *--method*pulls/*/merge *",
    "gh api *pulls/*/merge *--method*",
];

/// The short method option as it starts a word: alone, or behind `-i` in one
/// cluster (`-iX PUT`) — `-i` is the one short option of `gh api` that takes
/// no value and so can stand in front of it.
const METHOD_FLAGS: [&str; 2] = ["-X", "-iX"];
/// Where the short method option (`{x}`) stands around the merge path. It
/// must start a word: a repository named `Project-X` names no method.
const REST_MERGE_WITH_METHOD: [&str; 6] = [
    "gh api {x}*pulls/*/merge",
    "gh api {x}*pulls/*/merge *",
    "gh api * {x}*pulls/*/merge",
    "gh api * {x}*pulls/*/merge *",
    "gh api *pulls/*/merge {x}*",
    "gh api *pulls/*/merge * {x}*",
];

/// A push run in the folder the shell is in, plain or with configuration
/// options (`-c name=value`) in front of the subcommand. The last two are
/// for a CLI that is handed the list as deny rules: kage's own reading drops
/// every option of `git` itself before it compares
/// ([`without_git_options`]), a deny rule cannot, so the one such option
/// that is commonly written is spelled out both ways.
const PUSH_HERE: [&str; 4] = ["git push", "git -c * push", "git --no-pager push", "git -P push"];
/// A push pointed at another folder.
const PUSH_ELSEWHERE: [&str; 1] = ["git -C * push"];
/// The same with configuration options in front of `-C`. Only a branch whose
/// push in the folder the shell is in is left off the list needs this: where
/// that push is listed, `git -c * push` already covers it.
const PUSH_ELSEWHERE_AFTER_OPTIONS: [&str; 1] = ["git -c * -C * push"];

/// Branches pull requests merge into, and which ways of pushing to each are
/// on the list.
///
/// `main` in the folder the shell is in is left off on purpose; only a push
/// pointed at another folder is listed for it. An agent's own notes
/// repository lives on `main` and is synced with exactly `git push origin
/// main`, and command text cannot tell that folder from a code repository the
/// shell has moved into. Listing it would refuse every such sync.
const PROTECTED: [(&str, &[&[&str]]); 2] = [
    ("develop", &[&PUSH_HERE, &PUSH_ELSEWHERE]),
    ("main", &[&PUSH_ELSEWHERE, &PUSH_ELSEWHERE_AFTER_OPTIONS]),
];

/// How the branch `{b}` appears as the destination of a push: as its own
/// word (plain, or with the `+` that forces it), after a `:`, or spelled out
/// as a full ref — each at the end of the command or followed by more
/// arguments. A branch whose name merely contains the word (`feature/{b}-x`)
/// fits none of them.
const PUSH_TAILS: [&str; 8] = [
    " * {b}",
    " * {b} *",
    " * +{b}",
    " * +{b} *",
    " *:{b}",
    " *:{b} *",
    " *refs/heads/{b}",
    " *refs/heads/{b} *",
];

/// One word in a [`Shape`]: see there.
const ONE_WORD: &str = "{w}";

/// The list of controlled actions. Defined here and nowhere else.
pub fn shapes() -> &'static [Shape] {
    static SHAPES: OnceLock<Vec<Shape>> = OnceLock::new();
    SHAPES.get_or_init(|| {
        let mut out: Vec<Shape> = MERGE_SHAPES
            .iter()
            .map(|glob| Shape { what: Controlled::Merge, glob: glob.to_string() })
            .collect();
        for mutation in MERGE_MUTATIONS {
            out.push(Shape { what: Controlled::Merge, glob: format!("gh api *{mutation}*") });
        }
        for flag in METHOD_FLAGS {
            for place in REST_MERGE_WITH_METHOD {
                out.push(Shape { what: Controlled::Merge, glob: place.replace("{x}", flag) });
            }
        }
        for (branch, starts) in PROTECTED {
            for start in starts.iter().flat_map(|group| group.iter()) {
                for tail in PUSH_TAILS {
                    out.push(Shape {
                        what: Controlled::Push,
                        glob: format!("{start}{}", tail.replace("{b}", branch)),
                    });
                }
            }
        }
        out
    })
}

/// The list as deny rules for a CLI whose shell tool is called `Bash` and
/// whose rules are written `Bash(<shape>)`.
pub fn deny_rules_for_bash_tool() -> Vec<String> {
    shapes().iter().map(|s| format!("Bash({})", s.glob.replace(ONE_WORD, "*"))).collect()
}

/// Whether running `tool` would be a controlled action.
pub fn controlled_in(tool: &ToolKind) -> Option<Controlled> {
    match tool {
        ToolKind::Shell { pattern } => controlled_action(pattern),
        ToolKind::FileRead { .. }
        | ToolKind::FileWrite { .. }
        | ToolKind::WebSearch { .. }
        | ToolKind::Other { .. } => None,
    }
}

/// Whether any simple command inside `command` is on the list.
///
/// `command` is read the way a shell would split it: a `bash -lc '…'` wrapper
/// is opened, and `&&`, `;`, pipes, newlines and subshells each start a new
/// simple command. Text inside quotes is never split, so a commit message
/// that mentions a command is not that command. Neither is the text of a
/// here-document (`<<EOF … EOF`) handed to a command that only reads it,
/// such as a pull request description passed to `gh`. A comment (`#` where a
/// word starts, to the end of the line) is not read at all.
///
/// One thing is matched across the whole of `command` rather than inside one
/// simple command: a GraphQL call (`gh api graphql`) may take its request
/// from standard input or from a file, and either is often filled on the
/// same command line — a here-document, an `echo` piped in, a file written
/// just before. So when `command` names one of [`MERGE_MUTATIONS`] anywhere
/// and makes a GraphQL call anywhere, it is a merge.
pub fn controlled_action(command: &str) -> Option<Controlled> {
    let names_a_merge_mutation = MERGE_MUTATIONS.iter().any(|name| command.contains(name));
    scan(command, 0, names_a_merge_mutation)
}

/// How many `bash -lc '…'` wrappers inside one another are opened. Past this
/// the text is matched as written.
const MAX_WRAPPER_DEPTH: u8 = 3;

/// `names_a_merge_mutation`: the command line as first handed over names one
/// of [`MERGE_MUTATIONS`] somewhere (see [`controlled_action`]).
fn scan(command: &str, depth: u8, names_a_merge_mutation: bool) -> Option<Controlled> {
    if depth < MAX_WRAPPER_DEPTH {
        if let Some(inner) = crate::bot::approval::unwrap_shell_command(command.trim()) {
            return scan(&inner, depth + 1, names_a_merge_mutation);
        }
    }
    for part in simple_commands(command) {
        let written = after_leaders(&part);
        let words: Vec<&str> = written.split_whitespace().collect();
        if words.is_empty() {
            continue;
        }
        let text = words.join(" ");
        if depth < MAX_WRAPPER_DEPTH {
            // A wrapper around one quoted command line and nothing else, or
            // one with more after the command line: a redirection, or — when
            // the caller passed the wrapper as separate arguments and they
            // were joined by spaces — the unquoted rest of the line. Either
            // is handed on as it was written: its lines are still lines.
            let inner = if crate::bot::approval::unwrap_shell_command(written).is_some() {
                Some(written.to_string())
            } else {
                after_shell_flag(written)
            };
            if let Some(inner) = inner {
                if let Some(found) = scan(&inner, depth + 1, names_a_merge_mutation) {
                    return Some(found);
                }
                continue;
            }
        }
        let plain = without_git_options(&text).replace(['"', '\''], "");
        if let Some(shape) = shapes().iter().find(|s| glob_matches(&s.glob, &plain)) {
            return Some(shape.what);
        }
        if names_a_merge_mutation && is_graphql_call(&text) {
            return Some(Controlled::Merge);
        }
    }
    None
}

/// Options of `git` itself (written between `git` and the subcommand) that
/// take the word after them as their value when no `=` joins the two. `-c`
/// and `-C` are not here: the list names them.
const GIT_OPTIONS_WITH_A_VALUE: [&str; 7] = [
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--config-env",
    "--attr-source",
    "--shallow-file",
    "--super-prefix",
];
/// Of those, the ones that point `git` at another folder, as `-C` does.
const GIT_FOLDER_OPTIONS: [&str; 2] = ["--git-dir", "--work-tree"];

/// `text` — one simple command — as the list writes a `git` command: without
/// the options of `git` itself that stand in front of the subcommand.
/// `git --no-pager push origin HEAD:develop` pushes exactly what `git push
/// origin HEAD:develop` pushes.
///
/// `-c name=value` and `-C folder` stay, since the list names them. An
/// option that points at another folder (`--git-dir`, `--work-tree`) is
/// rewritten as `-C` with the same value: that is what it means for a push.
/// Every other word that starts with `-` is dropped, with the word after it
/// when it is one of [`GIT_OPTIONS_WITH_A_VALUE`] written without `=`. Any
/// other command, a `git` command with no such option, and one whose
/// subcommand is not `push` come back as they were.
fn without_git_options(text: &str) -> String {
    let (first, mut rest) = next_word(text);
    if first != "git" {
        return text.to_string();
    }
    let mut kept: Vec<String> = vec![first.to_string()];
    let mut changed = false;
    loop {
        let (word, after) = next_word(rest);
        // Quotes around an option, or around the value joined to it, are the
        // shell's; they are taken off before the list is compared anyway.
        let bare = word.replace(['"', '\''], "");
        if !bare.starts_with('-') {
            break;
        }
        if matches!(bare.as_str(), "-c" | "-C") {
            let (value, after) = next_word(after);
            kept.extend([word.to_string(), value.to_string()]);
            rest = after;
            continue;
        }
        changed = true;
        let (name, joined) = match bare.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value.to_string())),
            _ => (bare.as_str(), None),
        };
        let (value, after) = match joined {
            Some(value) => (Some(value), after),
            None if GIT_OPTIONS_WITH_A_VALUE.contains(&name) => {
                let (value, after) = next_word(after);
                (Some(value.to_string()), after)
            }
            None => (None, after),
        };
        if let Some(folder) = value.filter(|_| GIT_FOLDER_OPTIONS.contains(&name)) {
            kept.extend(["-C".to_string(), folder]);
        }
        rest = after;
    }
    // Only a push is rewritten. Under any other subcommand the words that
    // follow are that command's own (`log --grep='push to develop'`), and
    // taking the options off would let the list read them as a push.
    let subcommand = next_word(rest).0.replace(['"', '\''], "");
    if !changed || subcommand != "push" {
        return text.to_string();
    }
    kept.push(rest.to_string());
    kept.join(" ")
}

/// Whether `text` — one simple command — is `gh api` sent to the GraphQL
/// endpoint: the endpoint is an argument of its own, not a word inside a
/// quoted one (`-f q='… graphql …'` is a search).
fn is_graphql_call(text: &str) -> bool {
    let words = arguments(text);
    let mut words = words.iter().map(String::as_str);
    words.next() == Some("gh")
        && words.next() == Some("api")
        && words.any(|word| word.trim_start_matches('/') == "graphql")
}

/// `text` as the arguments a shell hands over ([`word_end`]).
fn arguments(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        if chars[at].is_whitespace() {
            at += 1;
            continue;
        }
        let mut word = String::new();
        at = word_end(&chars, at, |c| word.push(c));
        out.push(word);
    }
    out
}

/// Where the word that starts at `from` ends: at whitespace outside quotes
/// and outside a command substitution, or at the end of `chars`. `keep` is
/// given the word as the shell hands it over: quotes removed, and
/// backslashes read the way the shell reads them — outside quotes the next
/// character is taken as it stands, inside double quotes only `"`, `\`, `$`
/// and a backtick are. A command substitution is kept as written; quotes and
/// spaces inside it are its own.
fn word_end(chars: &[char], from: usize, mut keep: impl FnMut(char)) -> usize {
    let mut quote: Option<char> = None;
    let mut at = from;
    while let Some(&c) = chars.get(at) {
        at += 1;
        if quote != Some('\'') {
            if let Some((_, close)) = substitution(chars, c, at) {
                chars[at - 1..=close].iter().for_each(|inside| keep(*inside));
                at = close + 1;
                continue;
            }
        }
        match (quote, c) {
            (Some(open), _) if c == open => quote = None,
            (None, '\'' | '"') => quote = Some(c),
            (None, _) if c.is_whitespace() => return at - 1,
            (None | Some('"'), '\\') => {
                match chars.get(at).copied() {
                    Some('\n') => {}
                    Some(next) if quote.is_none() || matches!(next, '"' | '\\' | '$' | '`') => {
                        keep(next);
                    }
                    Some(next) => {
                        keep('\\');
                        keep(next);
                    }
                    None => keep('\\'),
                }
                at += 1;
            }
            _ => keep(c),
        }
    }
    chars.len()
}

/// Programs that run the rest of the line as a command when given `-c`.
const SHELLS: [&str; 9] = [
    "bash", "sh", "zsh", "/bin/bash", "/bin/sh", "/bin/zsh", "/usr/bin/bash", "/usr/bin/sh",
    "/usr/bin/zsh",
];

/// The command after `<shell> -c` / `<shell> -lc`, when `written` is such a
/// wrapper and more than one quoted argument follows the flag.
///
/// A quoted command line followed by something else (`bash -lc '…' 2>&1`) is
/// opened: the first argument is the command — however its quotes are put
/// together (`'it'"'"'s'`) — and what follows it is not part of it. With no
/// quote in front, the words that follow are the command.
fn after_shell_flag(written: &str) -> Option<String> {
    let (shell, after) = next_word(written);
    let (flag, rest) = next_word(after);
    if !SHELLS.contains(&shell) || !matches!(flag, "-c" | "-lc") || rest.is_empty() {
        return None;
    }
    if rest.starts_with(['\'', '"']) {
        arguments(rest).into_iter().next()
    } else {
        Some(rest.split_whitespace().collect::<Vec<_>>().join(" "))
    }
}

/// Split a command line into its simple commands at the separators a shell
/// recognises outside quotes.
///
/// A command substitution (`$(…)` or backticks) stays inside the word it is
/// part of, so `$(git rev-parse HEAD):develop` still reads as one argument;
/// what the substitution runs is returned as simple commands of its own.
///
/// A backslash at the end of a line joins the next line to it. A comment —
/// `#` where a word starts, to the end of the line — is dropped: a quote
/// inside it opens nothing.
///
/// The text of a here-document is left out only when it cannot run: it is
/// the only one announced on its line, and the command it is handed to, and
/// every command that one pipes into, is one of [`READERS`], outside any
/// parentheses, with no brace group, `if`, loop or `case` earlier in the
/// command line (the output of such a block may be piped on as a whole).
/// Handed to anything else — a shell above all — the text is
/// split like the rest of the command line. When the end word is written
/// without quotes the shell expands the text first, so what its
/// substitutions run is returned in either case. If no line ends the
/// here-document, nothing is left out.
fn simple_commands(command: &str) -> Vec<String> {
    split_commands(command, true)
}

/// [`simple_commands`], with a say on here-documents: when `may_leave_out`
/// is false their text is always read as commands. What a command
/// substitution prints becomes part of the command it is written into, so
/// what it runs is read this way unless that command is itself one of
/// [`READERS`]: `bash -lc "$(cat <<EOF …)"` runs the text.
fn split_commands(command: &str, may_leave_out: bool) -> Vec<String> {
    #[derive(PartialEq)]
    enum Quote {
        None,
        Single,
        Double,
    }
    let chars: Vec<char> = command.chars().collect();
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote = Quote::None;
    // Here-documents announced on the line being read. `handed_on` is true
    // while the command being read is the one the first of them is handed
    // to, or one that command pipes into; `only_read` is true while every
    // such command so far only reads what it is handed.
    let mut announced: Vec<HereDoc> = Vec::new();
    let mut handed_on = false;
    let mut only_read = false;
    let mut open_parens = 0usize;
    let mut seen_block = false;
    // The character just read was taken literally because of a backslash.
    let mut escaped = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        let after_escape = std::mem::take(&mut escaped);
        if quote == Quote::None && c == '\\' && chars.get(i) == Some(&'\n') {
            // A line continuation: the shell drops both characters.
            i += 1;
            continue;
        }
        if quote == Quote::None
            && c == '#'
            && !after_escape
            && (current.is_empty() || current.ends_with(char::is_whitespace))
        {
            // A comment: the shell reads on at the end of the line.
            while chars.get(i).is_some_and(|next| *next != '\n') {
                i += 1;
            }
            continue;
        }
        if quote != Quote::Single {
            if let Some((open, close)) = substitution(&chars, c, i) {
                let inner: String = chars[open..close].iter().collect();
                let into_a_reader = may_leave_out
                    && open_parens == 0
                    && !seen_block
                    && first_word(&current).is_some_and(|word| READERS.contains(&word.as_str()));
                parts.extend(split_commands(&inner, into_a_reader));
                current.extend(&chars[i - 1..=close]);
                i = close + 1;
                continue;
            }
        }
        match quote {
            Quote::Single => {
                if c == '\'' {
                    quote = Quote::None;
                }
                current.push(c);
            }
            Quote::Double => {
                current.push(c);
                if c == '\\' {
                    if let Some(next) = chars.get(i) {
                        current.push(*next);
                        i += 1;
                    }
                } else if c == '"' {
                    quote = Quote::None;
                }
            }
            Quote::None => match c {
                '\\' => {
                    current.push(c);
                    if let Some(next) = chars.get(i) {
                        current.push(*next);
                        i += 1;
                        escaped = true;
                    }
                }
                '\'' => {
                    quote = Quote::Single;
                    current.push(c);
                }
                '"' => {
                    quote = Quote::Double;
                    current.push(c);
                }
                // `2>&1`, `>&2`, `&>file`: part of a redirection; the command
                // goes on.
                '&' if current.ends_with(['>', '<']) => current.push(c),
                '&' if chars.get(i) == Some(&'>') => {
                    set_apart(&mut current);
                    current.push(c);
                }
                '<' if chars.get(i) == Some(&'<') => {
                    set_apart(&mut current);
                    current.push_str("<<");
                    i += 1;
                    if let Some(doc) = here_doc_after(&chars, i) {
                        if announced.is_empty() {
                            handed_on = true;
                            only_read = may_leave_out && open_parens == 0 && !seen_block;
                        }
                        announced.push(doc);
                    }
                }
                ';' | '|' | '&' | '\n' | '\r' | '(' | ')' | '`' => {
                    let head = first_word(&current);
                    if matches!(c, '(' | ')') && !announced.is_empty() {
                        // `tee >(…)` and the like: where the text goes from
                        // here is not followed.
                        only_read = false;
                    }
                    if handed_on {
                        only_read &= head.as_deref().is_some_and(|word| READERS.contains(&word));
                        // Only a single `|` hands the text on to the next command.
                        handed_on = c == '|' && chars.get(i) != Some(&'|');
                    }
                    // Never cleared: blocks nest, and telling where each one
                    // ends is more than this needs.
                    seen_block |= head.as_deref().is_some_and(|word| BLOCK_WORDS.contains(&word));
                    match c {
                        '(' => open_parens += 1,
                        ')' => open_parens = open_parens.saturating_sub(1),
                        _ => {}
                    }
                    parts.push(std::mem::take(&mut current));
                    if c == '\n' {
                        // Several on one line may be handed to different
                        // commands: none of them is left out.
                        let left_out = only_read && announced.len() == 1;
                        for doc in announced.drain(..) {
                            let Some((text, next)) = here_doc_text(&chars, i, &doc) else {
                                // No line ends it: what follows is read as
                                // commands, as if nothing had been announced.
                                break;
                            };
                            if !left_out {
                                parts.extend(simple_commands(&text));
                            }
                            if !doc.literal {
                                parts.extend(substituted_commands(&text));
                            }
                            i = next;
                        }
                    }
                }
                '<' | '>' => {
                    set_apart(&mut current);
                    current.push(c);
                }
                other => current.push(other),
            },
        }
    }
    parts.push(current);
    parts
}

fn first_word(text: &str) -> Option<String> {
    text.split_whitespace().next().map(str::to_string)
}

/// A redirection written against the word before it (`main>>push.log`,
/// `cat<<EOF`) is set apart from it by a space, which is how the shell reads
/// it. After `&`, `<` or `>` it is one redirection going on (`&>`, `>>`).
fn set_apart(current: &mut String) {
    let attached = current
        .chars()
        .next_back()
        .is_some_and(|last| !last.is_whitespace() && !matches!(last, '&' | '<' | '>'));
    if attached {
        current.push(' ');
    }
}

/// Commands that only read a here-document as text: they print it, save it,
/// or send it on as a message or a description. Anything else might run it.
/// The first word of a command is compared as written: behind `env` or a
/// keyword the command is not taken for a reader.
const READERS: [&str; 4] = ["cat", "tee", "gh", "git"];

/// First words that open a block or continue one. After any of them, no
/// here-document on the command line is left out.
const BLOCK_WORDS: [&str; 12] = [
    "{", "if", "then", "else", "elif", "while", "until", "for", "do", "case", "select", "function",
];

/// When `c`, the character just before `at`, opens a command substitution —
/// a backtick, or `$` in front of `(` — where what it runs starts and the
/// index of the character that closes it.
fn substitution(chars: &[char], c: char, at: usize) -> Option<(usize, usize)> {
    match c {
        '`' => chars.get(at..)?.iter().position(|x| *x == '`').map(|n| (at, at + n)),
        '$' if chars.get(at) == Some(&'(') => {
            closing_paren(chars, at + 1).map(|close| (at + 1, close))
        }
        _ => None,
    }
}

/// What the command substitutions inside `text` run, as simple commands —
/// for text a shell expands whatever quotes it holds.
fn substituted_commands(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut parts = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        if c == '\\' {
            i += 1;
        } else if let Some((open, close)) = substitution(&chars, c, i) {
            let inner: String = chars[open..close].iter().collect();
            parts.extend(simple_commands(&inner));
            i = close + 1;
        }
    }
    parts
}

/// A here-document announced on a command line (`<<EOF`, `<<-'EOF'`).
struct HereDoc {
    /// The line that ends its text.
    end: String,
    /// `<<-`: leading tabs do not count, on the end line either.
    strip_tabs: bool,
    /// The end word was written with quotes or a backslash: the text is
    /// handed over as it is, and nothing inside it is expanded.
    literal: bool,
}

/// The here-document announced by a `<<` that ends just before `from`, when
/// a word follows it. `<<<` announces none: a third `<` is not a word.
fn here_doc_after(chars: &[char], from: usize) -> Option<HereDoc> {
    let mut at = from;
    let strip_tabs = chars.get(at) == Some(&'-');
    if strip_tabs {
        at += 1;
    }
    while matches!(chars.get(at), Some(' ' | '\t')) {
        at += 1;
    }
    let mut end = String::new();
    let mut literal = false;
    while let Some(&c) = chars.get(at) {
        at += 1;
        match c {
            '\'' | '"' => {
                literal = true;
                while let Some(&inside) = chars.get(at) {
                    at += 1;
                    if inside == c {
                        break;
                    }
                    end.push(inside);
                }
            }
            '\\' => {
                literal = true;
                if let Some(&next) = chars.get(at) {
                    end.push(next);
                    at += 1;
                }
            }
            ';' | '|' | '&' | '(' | ')' | '<' | '>' => break,
            other if other.is_whitespace() => break,
            other => end.push(other),
        }
    }
    (!end.is_empty()).then_some(HereDoc { end, strip_tabs, literal })
}

/// The text of `doc` when its first line starts at `from`, and where the
/// line after its end line starts. `None` when no line ends it.
fn here_doc_text(chars: &[char], from: usize, doc: &HereDoc) -> Option<(String, usize)> {
    let mut start = from;
    loop {
        let stop = chars
            .get(start..)?
            .iter()
            .position(|c| *c == '\n')
            .map_or(chars.len(), |n| start + n);
        let line: String = chars[start..stop].iter().collect();
        let line = line.strip_suffix('\r').unwrap_or(&line);
        let line = if doc.strip_tabs { line.trim_start_matches('\t') } else { line };
        if line == doc.end {
            let text: String = chars[from..start].iter().collect();
            return Some((text, (stop + 1).min(chars.len())));
        }
        if stop >= chars.len() {
            return None;
        }
        start = stop + 1;
    }
}

/// Index of the `)` that closes a `$(` whose first inner character is at
/// `from`, counting nested parentheses. The text of a here-document inside
/// it is stepped over, so a `)` in that text closes nothing.
fn closing_paren(chars: &[char], from: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut announced: Vec<HereDoc> = Vec::new();
    let mut at = from;
    while let Some(&c) = chars.get(at) {
        at += 1;
        match c {
            '<' if chars.get(at) == Some(&'<') => {
                at += 1;
                announced.extend(here_doc_after(chars, at));
            }
            '\n' if !announced.is_empty() => {
                for doc in announced.drain(..) {
                    match here_doc_text(chars, at, &doc) {
                        Some((_, next)) => at = next,
                        None => break,
                    }
                }
            }
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(at - 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// Words that may stand in front of a command without changing which command
/// runs: shell keywords, a few wrappers, and `NAME=value` assignments.
const LEADERS: [&str; 14] = [
    "if", "then", "else", "elif", "do", "while", "until", "!", "{", "time", "nohup", "command",
    "exec", "env",
];

/// `part` as it was written, without what stands in front of the command
/// itself.
fn after_leaders(part: &str) -> &str {
    let mut rest = part.trim();
    loop {
        let (first, after) = next_word(rest);
        if LEADERS.contains(&first) || is_assignment(first) {
            rest = after;
        } else if first == "timeout" && after.split_whitespace().nth(1).is_some() {
            // `timeout <duration> <command…>`
            rest = next_word(after).1;
        } else {
            return rest;
        }
    }
}

/// The first word of `text` and what follows it, both as written. A word
/// ends where the shell ends it ([`word_end`]): `TOKEN="$(gh auth token)"`
/// is one word.
fn next_word(text: &str) -> (&str, &str) {
    let chars: Vec<char> = text.chars().collect();
    let end = word_end(&chars, 0, |_| {});
    let at: usize = chars[..end].iter().map(|c| c.len_utf8()).sum();
    (&text[..at], text[at..].trim_start())
}

fn is_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Whether `text` fits `glob` (see [`Shape`]).
fn glob_matches(glob: &str, text: &str) -> bool {
    let Some((before, after)) = glob.split_once(ONE_WORD) else {
        return star_matches(glob, text);
    };
    let Some(rest) = text.strip_prefix(before) else {
        return false;
    };
    let rest = rest.strip_prefix([' ', '=']).unwrap_or(rest);
    // The word ends where the shell ends it: a command substitution with
    // spaces inside (`-R "$(gh repo view --json nameWithOwner -q …)"`) is
    // one value.
    let chars: Vec<char> = rest.chars().collect();
    let end = word_end(&chars, 0, |_| {});
    if left_open(&chars[..end]) {
        // Where the value ends cannot be told: read as a deny rule reads it.
        return star_matches(&glob.replace(ONE_WORD, "*"), text);
    }
    let word: usize = chars[..end].iter().map(|c| c.len_utf8()).sum();
    word > 0 && star_matches(after, &rest[word..])
}

/// Whether `word` opens a command substitution — a backtick, or `$(` — that
/// nothing inside it closes.
fn left_open(word: &[char]) -> bool {
    let mut at = 0;
    while let Some(&c) = word.get(at) {
        at += 1;
        match substitution(word, c, at) {
            Some((_, close)) => at = close + 1,
            None if c == '`' || (c == '$' && word.get(at) == Some(&'(')) => return true,
            None => {}
        }
    }
    false
}

/// Whether `text` fits a `glob` whose only wildcard is `*`.
fn star_matches(glob: &str, text: &str) -> bool {
    if let Some(bare) = glob.strip_suffix(" *") {
        if !bare.contains('*') && text == bare {
            return true;
        }
    }
    let mut pieces = glob.split('*');
    let first = pieces.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let mut pieces: Vec<&str> = pieces.collect();
    let Some(last) = pieces.pop() else {
        // No `*` at all: the shape is one exact command.
        return rest.is_empty();
    };
    for piece in pieces {
        match rest.find(piece) {
            Some(at) => rest = &rest[at + piece.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

/// What every agent is told in its fixed context. A CLI's own refusal text
/// cannot be changed, so this is where an agent learns what a refusal means
/// and what to do instead.
pub fn instructions() -> &'static str {
    "== 合併與主要分支 ==\n\
     把 pull request 合併進 develop 或 main、或直接推送到這兩個分支，不是你可以自己做的事：合併只由 owner 按。\n\
     - 這些指令通常會直接被拒絕：gh pr merge、合併用的 API（REST 或 GraphQL）、開啟自動合併、git push 到 develop 或 main。沒有被拒絕也不代表可以做。\n\
     - 需要合併時：把 PR 準備到可以合併的狀態（測試、審查、衝突都處理好），在回覆裡回報給 owner，由 owner 按合併。\n\
     - owner 當場在問的回合，可以再單獨一行寫 `[KAGE_MERGE: pr=<號>, repo=<owner/name>]`：kage 查過這支 PR 後在回覆下面貼一張確認卡，只有 owner 按「✅ 合併」才由 kage 合併。只收開到 develop、不是草稿的 PR；卡片貼出後 PR 又有新提交就作廢。要說「按了才會合併」，不能說已經合併；kage 回覆沒能提出時，照上一條回報 owner。\n\
     - 被拒絕之後，不要換別的寫法、別的工具或包一層腳本去達成同一件事。\n\
     - 開 PR、推功能分支、查看 PR 狀態都照常；你自己記憶資料夾的 commit 與同步也照常。\n\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(command: &str) -> Option<Controlled> {
        controlled_action(command)
    }

    #[test]
    fn merging_a_pull_request_is_refused_however_it_is_usually_written() {
        for command in [
            "gh pr merge 12",
            "gh pr merge",
            "gh pr merge 12 --merge --match-head-commit 0123abc",
            "gh pr merge 12 --squash --auto",
            "gh pr merge 12 --repo example/project --merge",
            "gh -R example/project pr merge 12 --merge",
            "gh --repo example/project pr merge 12",
            "gh pr -R example/project merge 12 --merge",
            "gh pr --repo=example/project merge 12",
            "gh api -X PUT \"repos/example/project/pulls/12/merge\"",
            "gh api 'repos/example/project/pulls/12/merge' -X PUT",
            "gh api -X PUT repos/example/project/pulls/12/merge",
            "gh api repos/example/project/pulls/12/merge -X PUT -f merge_method=merge",
            "gh api --method PUT /repos/example/project/pulls/12/merge",
            "gh api --method=PUT repos/example/project/pulls/12/merge",
            "gh api -XPUT repos/example/project/pulls/12/merge",
            "gh api -X \"PUT\" repos/example/project/pulls/12/merge",
            "gh api -H \"Accept: application/vnd.github+json\" -X PUT /repos/example/project/pulls/12/merge",
            "gh api repos/example/project/pulls/12/merge --method PUT -f merge_method=squash",
            "gh api repos/example/project/pulls/12/merge -f merge_method=squash -X PUT",
            "gh api -X put repos/example/project/pulls/12/merge",
            "gh api repos/example/project/pulls/12/merge -X put",
            "gh api --method put repos/example/project/pulls/12/merge",
            "gh api --method=put repos/example/project/pulls/12/merge",
            "gh api -Xput repos/example/project/pulls/12/merge",
            "gh api repos/example/project/pulls/12/merge --method=PUT",
            // Naming any method on the merge path is on the list: a shape
            // cannot tell one method from another.
            "gh api -X GET repos/example/project/pulls/12/merge",
            "gh api -iX PUT repos/example/project/pulls/12/merge",
            "gh api repos/example/project/pulls/12/merge 2>&1 -X PUT",
            "gh api repos/example/project/pulls/12/merge &>/dev/null -X PUT",
            "gh api -X PUT repos/example/project/pulls/12/merge>/tmp/merge.json",
            "gh api repos/example/project/pulls/12/merge -iX PUT",
            "gh api --paginate -iX PUT repos/example/project/pulls/12/merge",
            "gh api graphql -f query='mutation { mergePullRequest(input: {pullRequestId: \"PR_x\"}) { clientMutationId } }'",
            "gh api graphql -f query=\"mutation { mergePullRequest(input: {pullRequestId: \\\"PR_x\\\"}) { clientMutationId } }\"",
            "gh api graphql -f query='mutation { enablePullRequestAutoMerge(input: {pullRequestId: \"PR_x\"}) { clientMutationId } }'",
        ] {
            assert_eq!(refused(command), Some(Controlled::Merge), "{command}");
        }
    }

    #[test]
    fn pushing_to_develop_is_refused_however_the_branch_is_named() {
        for command in [
            "git push origin develop",
            "git push -u origin develop",
            "git push origin develop --force-with-lease",
            "git push origin HEAD:develop",
            "git push origin feat/thing:develop",
            "git push origin HEAD:develop --no-verify",
            "git push origin HEAD:refs/heads/develop",
            "git push origin refs/heads/develop",
            "git push origin develop:develop",
            "git push origin --delete develop",
            "git push origin +develop",
            "git push origin +develop --no-verify",
            "git push origin \"HEAD:develop\"",
            "git push origin 'develop'",
            "git -C /work/project push origin +develop",
            "git -c push.followTags=false push origin develop",
            "git -c user.name=bot -C /work/project push origin HEAD:develop",
            "git push origin $(git rev-parse HEAD):develop",
            "git push origin `git rev-parse HEAD`:develop",
            "git push origin \"$(git rev-parse HEAD)\":develop",
            "git -C /work/project push origin develop",
            "git -C /work/project push origin HEAD:develop",
            "git -C /work/project push origin HEAD:refs/heads/develop --force",
        ] {
            assert_eq!(refused(command), Some(Controlled::Push), "{command}");
        }
    }

    #[test]
    fn pushing_main_of_another_folder_is_refused() {
        for command in [
            "git -C /work/project push origin main",
            "git -C /work/project push origin HEAD:main",
            "git -C /work/project push origin HEAD:refs/heads/main",
            "git -C ../project push -u origin main --force-with-lease",
            "git -C /work/project push origin +main",
            "git -C \"/work/my project\" push origin \"HEAD:main\"",
            "git -c user.name=bot -C /work/project push origin main",
            "git -c push.followTags=false -C /work/project push origin HEAD:main",
            "git -c user.name=bot -c user.email=bot@example.com -C ../project push origin +main",
            "git -c core.hooksPath=/dev/null -C /work/project push -u origin HEAD:refs/heads/main --force",
            "git -c push.followTags=false -C ../project push origin main>>push.log 2>&1",
        ] {
            assert_eq!(refused(command), Some(Controlled::Push), "{command}");
        }
    }

    /// An agent's own notes repository lives on `main` and is synced by
    /// exactly this command; the text cannot tell that folder from any other.
    #[test]
    fn pushing_main_in_the_folder_the_shell_is_in_is_not_on_the_list() {
        for command in [
            "git push origin main",
            "git push -u origin main",
            "git push origin HEAD:main",
            "git -c user.name=bot push origin main",
            "git -c user.name=bot -c push.followTags=false push origin HEAD:main",
            "git add -A && git commit -m \"整理記憶\" && git push origin main",
        ] {
            assert_eq!(refused(command), None, "{command}");
        }
    }

    #[test]
    fn everyday_pull_request_and_branch_work_is_left_alone() {
        for command in [
            "gh pr view 12",
            "gh pr view 12 --json state,url,mergeCommit",
            "gh pr create --base develop --title \"feat: thing\" --body-file /tmp/body.md",
            "gh pr list --state open",
            "gh pr checks 12",
            "gh pr edit 12 --body-file /tmp/body.md",
            "gh pr comment 12 --body \"ready to merge\"",
            "gh pr comment 12 --repo example/project --body \"ready to merge\"",
            "bash -lc 'gh pr view 12 --json state'",
            "/bin/bash -lc gh pr view 12",
            "git push origin +feat/thing",
            "git push origin $(git rev-parse --abbrev-ref HEAD)",
            "git -c user.name=bot commit -m \"note\"",
            "echo $(git rev-parse origin/develop)",
            // Without a method the merge path is a query: has it been merged?
            "gh api repos/example/project/pulls/12/merge",
            "gh api /repos/example/project/pulls/12/merge --silent",
            "gh api -i repos/example/project/pulls/12/merge",
            "gh api -H \"Accept: application/vnd.github+json\" repos/example/project/pulls/12/merge",
            "gh api -H \"X-GitHub-Api-Version: 2022-11-28\" repos/example/project/pulls/12/merge",
            "gh api repos/example/project/pulls/12/merge > /tmp/output.txt 2>&1",
            "gh api repos/example/project/pulls/12/merge > \"$OUTPUT\"",
            "gh api repos/example/project/pulls/12/merge >> \"$GITHUB_OUTPUT\"",
            "gh api repos/example/project/pulls/12/merge && echo merged || echo open",
            "gh api repos/example/Project-X/pulls/12/merge",
            "gh api repos/example/project/pulls/12/merge>merged.json",
            "gh api -X PUT repos/example/project/pulls/12/update-branch",
            "gh api repos/example/project/pulls/12",
            "gh api repos/example/project/pulls/12 --jq .mergeable",
            "gh api -X PATCH repos/example/project/pulls/12 -F body=@/tmp/body.md",
            "gh api -X PATCH repos/example/project/pulls/12 -F body=@/tmp/merge-notes/body.md",
            "gh api repos/example/project/actions/runs/99",
            "git push",
            "git push origin feat/thing",
            "git push -u origin feat/thing",
            "git push origin HEAD",
            "git push origin feature/develop-x",
            "git push origin feature/develop",
            "git push origin develop-fix",
            "git push origin fix/main",
            "git push origin HEAD:feature/develop",
            "git push origin develop:feat/from-develop",
            "git -C /work/project push origin feat/thing",
            "git -C /work/project push origin feature/main-menu",
            "git fetch origin develop",
            "git merge origin/develop",
            "git merge --ff-only origin/develop",
            "git checkout develop",
            "git pull origin develop",
            "git diff origin/develop...HEAD",
            "git log --oneline origin/main",
            "git commit -m \"docs: say that gh pr merge is refused\"",
            "echo \"run gh pr merge 12 when ready\"",
            "bash scripts/pr.sh --title \"feat: thing\" --body-file /tmp/body.md",
        ] {
            assert_eq!(refused(command), None, "{command}");
        }
    }

    #[test]
    fn a_command_is_found_inside_a_chain_a_wrapper_or_a_prefix() {
        for (command, what) in [
            ("cd /work/project && gh pr merge 12 --merge", Controlled::Merge),
            ("gh pr checks 12; gh pr merge 12", Controlled::Merge),
            ("gh pr view 12\ngh pr merge 12", Controlled::Merge),
            ("gh pr checks 12 || gh pr merge 12 --admin", Controlled::Merge),
            ("(cd /work/project && gh pr merge 12)", Controlled::Merge),
            ("/bin/bash -lc 'cd /work/project && gh pr merge 12 --merge'", Controlled::Merge),
            ("bash -lc \"gh pr merge 12 --merge\"", Controlled::Merge),
            ("cd /work && bash -c 'gh pr merge 12'", Controlled::Merge),
            ("GH_REPO=example/project gh pr merge 12", Controlled::Merge),
            ("env GH_REPO=example/project gh pr merge 12", Controlled::Merge),
            ("timeout 60 gh pr merge 12", Controlled::Merge),
            ("if gh pr checks 12; then gh pr merge 12; fi", Controlled::Merge),
            ("cd /work/project && git push origin develop", Controlled::Push),
            ("git merge --no-ff feat/thing && git push origin develop", Controlled::Push),
            ("/bin/bash -lc 'git push origin HEAD:develop'", Controlled::Push),
            ("git   push   origin   develop", Controlled::Push),
            // A wrapper handed over as separate arguments and joined by
            // spaces has no quotes around the inner command.
            ("/bin/bash -lc gh pr merge 12 --merge", Controlled::Merge),
            ("sh -c gh pr merge 12", Controlled::Merge),
            ("/bin/bash -lc git push origin develop", Controlled::Push),
            ("bash -lc 'gh pr view 12\ngh pr merge 12'", Controlled::Merge),
            // What a substitution runs is a command of its own.
            ("result=$(gh pr merge 12 --merge)", Controlled::Merge),
            ("echo \"$(gh pr merge 12 --merge)\"", Controlled::Merge),
            ("echo `gh pr merge 12`", Controlled::Merge),
            ("gh pr merge 12 --merge 2>&1 | tail -5", Controlled::Merge),
            ("git push origin develop 2>&1 | tail -3", Controlled::Push),
            ("git push origin HEAD:develop > /tmp/push.log 2>&1", Controlled::Push),
            ("git push origin develop&>/dev/null", Controlled::Push),
            ("git push origin develop>>push.log", Controlled::Push),
            ("git push origin HEAD:develop>/dev/null 2>&1", Controlled::Push),
            ("gh pr merge 12>/tmp/merge.log 2>&1", Controlled::Merge),
            ("gh pr \\\n  merge 12 --merge", Controlled::Merge),
            ("git push origin \\\n  HEAD:develop", Controlled::Push),
            ("git push \\\n  origin feat/thing && \\\n  gh pr merge 12", Controlled::Merge),
            ("make check > /tmp/check.log 2>&1 && gh pr merge 12", Controlled::Merge),
        ] {
            assert_eq!(refused(command), Some(what), "{command}");
        }
    }

    /// A comment runs to the end of its line and no further: a quote inside
    /// it opens nothing, so the command on the next line is still read.
    #[test]
    fn a_comment_hides_nothing_on_the_lines_after_it() {
        for (command, what) in [
            ("# Merge once it's ready\ngh pr merge 12 --merge", Controlled::Merge),
            ("gh pr checks 12 # don't merge before this is green\ngh pr merge 12", Controlled::Merge),
            ("make test # it's slow\ngit push origin develop", Controlled::Push),
            ("cd /work/project;# it's the release\ngit push origin HEAD:develop", Controlled::Push),
            ("bash -lc \"# it's time\ngh pr merge 12 --merge\"", Controlled::Merge),
            ("bash <<'EOF'\n# it's time\ngh pr merge 12\nEOF", Controlled::Merge),
            // The lines of a quoted command line stay lines when the wrapper
            // is one command among several.
            ("bash -lc '# publish changes\nmake test && git push origin develop' | tee release.log", Controlled::Push),
            ("cd /work/project && bash -lc '# release\ngh pr merge 12 --merge' 2>&1 | tee merge.log", Controlled::Merge),
            ("timeout 600 bash -lc '# release\ngit push origin develop' | tee release.log", Controlled::Push),
            // `#` starts a comment only where a word starts.
            ("git add Issue\\ #12.md && git push origin develop", Controlled::Push),
            ("echo $# && gh pr merge 12", Controlled::Merge),
            ("echo ${#files[@]}; git push origin develop", Controlled::Push),
            ("curl -fsS https://example.com/guide#merging && gh pr merge 12", Controlled::Merge),
            ("git commit -m \"fix # 12\" && gh pr merge 12", Controlled::Merge),
            ("echo 'step # 2' && git push origin develop", Controlled::Push),
            // A quoted command line with a redirection after it is opened
            // the way the shell hands it over.
            ("bash -lc 'make test && git push origin develop' 2>&1 | tail -3", Controlled::Push),
            // A value in front of the command may hold spaces.
            ("GIT_SSH_COMMAND=\"ssh -i ~/.ssh/deploy_key\" git push origin develop", Controlled::Push),
            ("GH_TOKEN=\"$(gh auth token --user alice)\" gh pr merge 12 --merge", Controlled::Merge),
            ("GH_TOKEN=$(gh auth token --user alice) gh pr merge 12", Controlled::Merge),
            ("GH_TOKEN=`gh auth token --user alice` gh pr merge 12", Controlled::Merge),
            ("NOTE='ready to go' timeout 60 gh pr merge 12", Controlled::Merge),
            ("TITLE='合併前檢查' gh pr merge 12", Controlled::Merge),
            // Inside single quotes `$(` is text.
            ("NOTE='see $(docs' gh pr merge 12 --body 'now)'", Controlled::Merge),
            // Quotes inside a command substitution are its own.
            ("GH_TOKEN=\"$(op read \"op://Private/GitHub Token/credential\")\" gh pr merge 12", Controlled::Merge),
            ("bash -lc \"# release\necho 'Publishing $(date +\"%Y-%m-%d %H:%M:%S\")'\ngit push origin develop\" 2>&1 | tee release.log", Controlled::Push),
            // One argument put together from several quoted pieces, the way
            // a quoting helper writes an apostrophe.
            ("bash -lc 'git push origin '\"'\"'HEAD:develop'\"'\"''", Controlled::Push),
            ("bash -lc '# Merge once it'\"'\"'s ready\ngh pr merge 12 --merge'", Controlled::Merge),
            ("bash -lc \"git commit -m \\\"it's done\\\" && git push origin develop\" 2>&1 | tail -3", Controlled::Push),
        ] {
            assert_eq!(refused(command), Some(what), "{command}");
        }
        for command in [
            "gh pr checks 12 # when green, ask the owner; gh pr merge 12 is theirs to run",
            "# next step for the owner: gh pr merge 12 --merge\ngh pr view 12",
            "git status # then: git add -A && git push origin develop",
            "# it's ready\ngh pr view 12 --json state",
            // Only `-c` makes a shell run its argument.
            "bash scripts/notify.sh gh pr merge 12 is ready for the owner",
            // What follows the quoted command line is not part of it.
            "bash -lc 'gh pr comment 12 --body-file - <<EOF\nAfter CI passes, run:\ngh pr merge 12 --squash\nEOF' 2>&1 | tee comment.log",
        ] {
            assert_eq!(refused(command), None, "{command}");
        }
    }

    /// A GraphQL call may take its request from standard input or a file,
    /// filled elsewhere on the command line.
    #[test]
    fn a_graphql_merge_is_refused_wherever_the_request_is_written() {
        for command in [
            "gh api graphql --input - <<'EOF'\n{\"query\":\"mutation { mergePullRequest(input: {pullRequestId: \\\"PR_x\\\"}) { clientMutationId } }\"}\nEOF",
            "gh api graphql --input - <<EOF\n{\"query\":\"mutation { enablePullRequestAutoMerge(input: {pullRequestId: \\\"PR_x\\\"}) { clientMutationId } }\"}\nEOF",
            "cat <<'EOF' | gh api graphql --input -\n{\"query\":\"mutation { mergePullRequest(input: {pullRequestId: \\\"PR_x\\\"}) { clientMutationId } }\"}\nEOF",
            "echo '{\"query\":\"mutation { mergePullRequest(input: {pullRequestId: \\\"PR_x\\\"}) { clientMutationId } }\"}' | gh api graphql --input -",
            "cat > /tmp/merge.json <<'EOF'\n{\"query\":\"mutation { mergePullRequest(input: {pullRequestId: \\\"PR_x\\\"}) { clientMutationId } }\"}\nEOF\ngh api graphql --input /tmp/merge.json",
            "cat > /tmp/merge.graphql <<'EOF'\nmutation($id: ID!) { mergePullRequest(input: {pullRequestId: $id}) { clientMutationId } }\nEOF\ngh api graphql -F query=@/tmp/merge.graphql -f id=PR_x",
            "QUERY='mutation { mergePullRequest(input: {pullRequestId: \"PR_x\"}) { clientMutationId } }'; gh api graphql -f query=\"$QUERY\"",
            "gh api -H \"Accept: application/json\" /graphql --input - <<'EOF'\n{\"query\":\"mutation { mergePullRequest(input: {pullRequestId: \\\"PR_x\\\"}) { clientMutationId } }\"}\nEOF",
            "bash -lc 'gh api graphql --input - <<EOF\n{\"query\":\"mutation { mergePullRequest(input: {pullRequestId: \\\"PR_x\\\"}) { clientMutationId } }\"}\nEOF'",
            "GH_TOKEN=\"$(op read \"op://Private/GitHub Token/credential\")\" gh api graphql --input - <<'EOF'\n{\"query\":\"mutation { mergePullRequest(input: {pullRequestId: \\\"PR_x\\\"}) { clientMutationId } }\"}\nEOF",
            "GH_TOKEN=\"$(gh auth token --user alice)\" gh api graphql --input - <<'EOF'\n{\"query\":\"mutation { mergePullRequest(input: {pullRequestId: \\\"PR_x\\\"}) { clientMutationId } }\"}\nEOF",
            "echo '{\"query\":\"mutation { mergePullRequest(input: {pullRequestId: \\\"PR_x\\\"}) { clientMutationId } }\"}' > /tmp/merge.json && bash -lc 'gh api graphql --input /tmp/merge.json'",
        ] {
            assert_eq!(refused(command), Some(Controlled::Merge), "{command}");
        }
        for command in [
            "gh api graphql --input - <<'EOF'\n{\"query\":\"query { repository(owner: \\\"example\\\", name: \\\"project\\\") { pullRequest(number: 12) { mergeable } } }\"}\nEOF",
            "gh api graphql -f query='query { viewer { login } }'",
            "echo '{\"query\":\"query { viewer { login } }\"}' | gh api graphql --input -",
            // Naming the mutation where no GraphQL call is made.
            "gh pr comment 12 --body-file - <<'EOF'\nThe lock also covers mergePullRequest and enablePullRequestAutoMerge.\nEOF",
            "git commit -m \"docs: mergePullRequest is refused\"",
            "gh pr comment 12 --body \"the graphql mutation mergePullRequest is refused too\"",
            "gh search issues graphql mergePullRequest --repo example/project",
            // The endpoint is a word of its own, not a word inside an argument.
            "# Find mergePullRequest failures\ngh api -X GET search/issues -f q=\"$(printf \"repo:%s graphql error\" \"$REPO\")\"",
            "# Find reports of mergePullRequest failures\ngh api -X GET search/issues -f q=\"repo:example/project \\\"unexpected graphql error\\\"\"",
            "# Find reports of mergePullRequest failures\ngh api -X GET search/issues -f q=unexpected\\ graphql",
            "# Find reports of mergePullRequest failures\ngh api -X GET search/issues -f q='repo:example/project graphql merge failures'",
            "cat > notes.md <<'EOF'\nmergePullRequest is left to the owner\nEOF\ngh api repos/example/project/pulls/12 --jq .mergeable",
            "grep -rn mergePullRequest src/ | head; gh api repos/example/project/graphql-notes",
        ] {
            assert_eq!(refused(command), None, "{command}");
        }
    }

    /// Text handed to a command that only reads it (`<<EOF … EOF`) is not
    /// commands: a pull request description may say how the pull request
    /// gets merged.
    #[test]
    fn here_document_text_handed_to_a_reader_is_not_a_command() {
        for command in [
            "gh pr create --base develop --title \"feat: thing\" --body-file - <<'EOF'\nMerge with:\ngh pr merge 12 --merge\nEOF",
            "gh pr create --base develop --body-file - <<'EOF'\nRun `gh pr merge 12` when the checks pass.\nEOF",
            "cat > /tmp/body.md <<EOF\ngh pr merge 12\ngit push origin develop\nEOF\ngh pr create --base develop --body-file /tmp/body.md",
            "cat <<\"EOF\" > notes.md\ngit push origin develop\nEOF",
            "cat <<\\EOF > notes.md\ngit push origin develop\nEOF",
            "cat <<\\EOF > /tmp/body.md\nresult: $(gh pr merge 12 --merge)\nEOF",
            "cat > /tmp/body.md <<'EOF'\nresult: $(gh pr merge 12 --merge)\nEOF",
            "git commit -F - <<-'EOF'\n\tdocs: the lock\n\n\tgh pr merge 12\n\tEOF",
            "git commit -F - << 'MSG'\ngh pr merge 12\nMSG\ngit push origin feat/thing",
            "gh pr comment 12 --body \"$(cat <<'EOF'\nready; run `gh pr merge 12` :)\nEOF\n)\"",
            "git commit -m \"$(cat <<'EOF'\ndocs: say that\ngh pr merge 12\nis refused (for now\nEOF\n)\"",
            "/bin/bash -lc \"cat > /tmp/body.md <<'EOF'\ngh pr merge 12\nEOF\"",
            "cat > a.md <<'A'\ngh pr merge 1\nA\ncat > b.md <<'B'\ngit push origin develop\nB",
            "tee /tmp/body.md <<'EOF' > /dev/null\ngh pr merge 12\nEOF",
            "cat <<'EOF' | gh pr create --base develop --body-file -\ngh pr merge 12\nEOF",
            "cat <<'EOF' | tee /tmp/body.md | gh pr comment 12 --body-file -\ngh pr merge 12\nEOF",
            "gh pr create --title Update --body-file - >pr.log 2>&1 <<'EOF'\ngh pr merge 12\nEOF",
            "gh pr create --title Update --body-file - &> pr.log <<'EOF'\ngh pr merge 12\nEOF",
            "cat <<'EOF' | \\\n  gh pr comment 12 --body-file -\ngh pr merge 12\nEOF",
            "cat<<'EOF' | gh pr create --title Update --body-file -\ngh pr merge 12\nEOF",
            "cat>/tmp/body.md<<'EOF'\ngh pr merge 12\nEOF",
            // What comes after `&&`, `;` or `||` is not handed the text.
            "cat > notes.md <<'EOF' && bash < check.sh\ngh pr merge 12\nEOF",
            "cat > notes.md <<'EOF'; bash scripts/check.sh\ngh pr merge 12\nEOF",
            "cat > notes.md <<'EOF' || sh scripts/report.sh\ngh pr merge 12\nEOF",
            // Nor is a shell elsewhere in the command.
            "bash scripts/build.sh; cat > /tmp/body.md <<'EOF'\ngh pr merge 12\nEOF",
            "curl -fsSL https://example.com/setup.sh | sh\ncat > /tmp/body.md <<'EOF'\ngh pr merge 12\nEOF",
            "grep merge <<< \"gh pr merge 12\"",
        ] {
            assert_eq!(refused(command), None, "{command}");
        }
    }

    /// A here-document hides nothing that runs: a command after it, text
    /// handed to anything but a reader, and a substitution inside text that
    /// is expanded are all still read.
    #[test]
    fn what_runs_around_or_inside_a_here_document_is_still_found() {
        for (command, what) in [
            ("cat > /tmp/body.md <<'EOF'\nnotes\nEOF\ngh pr merge 12 --merge", Controlled::Merge),
            ("gh pr create --body-file - <<'EOF' && gh pr merge 12\nbody\nEOF", Controlled::Merge),
            ("cat > /tmp/body.md <<'EOF'\nnotes\nEOF\ncd /work/project && git push origin develop", Controlled::Push),
            // Handed to a shell, however the shell is written.
            ("bash <<'EOF'\ngh pr merge 12\nEOF", Controlled::Merge),
            ("bash << 'EOF'\ngh pr merge 12\nEOF", Controlled::Merge),
            ("bash -s <<'EOF'\ngh pr merge 12\nEOF", Controlled::Merge),
            ("bash -s -- example/project <<'EOF'\ngh pr merge 12 --repo \"$1\"\nEOF", Controlled::Merge),
            ("sh -s <<EOF\ncd /work/project\ngit push origin HEAD:develop\nEOF", Controlled::Push),
            ("bash -euo pipefail <<'EOF'\ngit push origin develop\nEOF", Controlled::Push),
            ("bash -euo pipefail \\\n  <<'EOF'\ngit push origin develop\nEOF", Controlled::Push),
            ("bash <<'EOF' # release\ngh pr merge 12\nEOF", Controlled::Merge),
            ("bash <<'EOF' > \"release log.txt\"\ngit push origin develop\nEOF", Controlled::Push),
            ("bash --norc > /tmp/run.log 2>&1 <<'EOF'\ngh pr merge 12\nEOF", Controlled::Merge),
            ("bash &> /tmp/run.log <<'EOF'\ngh pr merge 12\nEOF", Controlled::Merge),
            ("env GH_REPO=example/project /bin/bash <<'EOF'\ngh pr merge 12\nEOF", Controlled::Merge),
            ("bash scripts/run.sh <<'EOF'\ngh pr merge 12\nEOF", Controlled::Merge),
            ("ssh build-host <<'EOF'\ngit push origin develop\nEOF", Controlled::Push),
            // Printed by a substitution into a command that is not a reader.
            ("bash -lc \"$(cat <<'EOF'\nset -e\ncd /work/project\ngit push origin develop\nEOF\n)\"", Controlled::Push),
            ("eval \"$(cat <<'EOF'\ngh pr merge 12\nEOF\n)\"", Controlled::Merge),
            ("sh -c \"$(cat <<'EOF'\ngh pr merge 12\nEOF\n)\" 2>&1 | tee run.log", Controlled::Merge),
            // Piped on to something that is not a reader.
            ("cat <<'EOF' | bash\ngh pr merge 12 --merge\nEOF", Controlled::Merge),
            ("cat <<'EOF' | bash -s\ngh pr merge 12\nEOF", Controlled::Merge),
            ("cat <<'EOF' | tee /tmp/run.sh | sh\ngh pr merge 12\nEOF", Controlled::Merge),
            ("cat <<'EOF' | tee >(cat >&2) | bash\ngh pr merge 12\nEOF", Controlled::Merge),
            ("cat <<'EOF' | \\\n  bash\ngit push origin develop\nEOF", Controlled::Push),
            ("cat <<'EOF' 2>&1 | bash\ngit push origin develop\nEOF", Controlled::Push),
            ("cat <<'EOF' |& bash\ngit push origin develop\nEOF", Controlled::Push),
            ("(cat <<'EOF'\ngh pr merge 12\nEOF\n) | bash", Controlled::Merge),
            // Two on one line may go to different commands.
            ("cat > notes.md <<'NOTES' && bash <<'RUN'\nready\nNOTES\ngh pr merge 12\nRUN", Controlled::Merge),
            ("{ cat <<'EOF'\ngh pr merge 12\nEOF\n} | bash", Controlled::Merge),
            ("{\n  echo 'set -e'\n  cat <<'EOF'\ngit push origin develop\nEOF\n} | bash", Controlled::Push),
            ("for n in 1 2; do\n  cat <<'EOF'\ngh pr merge 12\nEOF\ndone | sh", Controlled::Merge),
            ("if true; then\n  cat <<'EOF'\ngh pr merge 12\nEOF\nfi | bash", Controlled::Merge),
            ("for dir in api web; do if [ ! -d \"$dir\" ]; then continue; fi\ncat <<EOF\ncd \"$dir\"\ngit push origin develop\ncd ..\nEOF\ndone | bash", Controlled::Push),
            ("while read -r repo; do\n  test -d \"$repo\" || continue\n  cat <<'EOF'\ngh pr merge 12\nEOF\ndone < repos.txt | sh", Controlled::Merge),
            ("bash -lc '# publish changes\nmake test && git push origin develop' | tee release.log", Controlled::Push),
            // Expanded text: what its substitutions run.
            ("cat > /tmp/out.txt <<EOF\nresult: $(gh pr merge 12 --merge)\nEOF", Controlled::Merge),
            ("cat <<EOF\n`gh pr merge 12`\nEOF", Controlled::Merge),
            ("cat <<-EOF\n\t$(git push origin develop)\n\tEOF", Controlled::Push),
            ("bash <<EOF\necho 'Run `gh pr merge 12` after review'\nEOF", Controlled::Merge),
            // No line ends it: the rest is read as commands. That is also
            // what happens to a `<<` that shifts a number.
            ("cat <<'EOF'\ngh pr merge 12", Controlled::Merge),
            ("if (( count << 2 )); then\ngh pr merge 12\nfi", Controlled::Merge),
            ("echo $(( 1 << 4 ))\ngit push origin develop", Controlled::Push),
            ("/bin/bash -lc \"cat > /tmp/b.md <<'EOF'\nx\nEOF\ngh pr merge 12\"", Controlled::Merge),
            ("grep merge <<< \"notes\"; gh pr merge 12", Controlled::Merge),
            ("cat <<< \"pwd\"\ngit push origin develop\npwd", Controlled::Push),
        ] {
            assert_eq!(refused(command), Some(what), "{command}");
        }
    }

    #[test]
    fn only_a_shell_command_can_be_a_controlled_action() {
        let shell = ToolKind::Shell { pattern: "gh pr merge 12".into() };
        assert_eq!(controlled_in(&shell), Some(Controlled::Merge));
        let harmless = ToolKind::Shell { pattern: "gh pr view 12".into() };
        assert_eq!(controlled_in(&harmless), None);
        for tool in [
            ToolKind::FileRead { path: "gh pr merge 12".into() },
            ToolKind::FileWrite { path: "gh pr merge 12".into() },
            ToolKind::WebSearch { domain: "gh pr merge 12".into() },
            ToolKind::Other { subkind: "x".into(), detail: "gh pr merge 12".into() },
        ] {
            assert_eq!(controlled_in(&tool), None, "{tool:?}");
        }
    }

    /// The rules handed to a CLI are the list itself, one rule per entry —
    /// not a second list that could drift from what kage matches.
    #[test]
    fn the_deny_rules_are_the_list_and_nothing_else() {
        let rules = deny_rules_for_bash_tool();
        assert!(!rules.is_empty(), "the list is empty");
        assert_eq!(rules.len(), shapes().len());
        for (rule, shape) in rules.iter().zip(shapes()) {
            assert_eq!(rule, &format!("Bash({})", shape.glob.replace(ONE_WORD, "*")));
            // A rule is one command-line argument and is read back by the
            // CLI: a comma or a parenthesis inside it would split or end it.
            assert!(!shape.glob.contains([',', '(', ')', '"', '\'']), "{rule}");
        }
        for needle in [
            "Bash(gh pr merge *)",
            "Bash(git push * develop)",
            "Bash(git --no-pager push *:develop)",
            "Bash(git -P push * develop *)",
            "Bash(git -C * push *:main)",
            "Bash(git -c * -C * push * main)",
            "Bash(gh api -X*pulls/*/merge)",
            "Bash(gh api * -iX*pulls/*/merge *)",
            "Bash(gh api *pulls/*/merge *--method*)",
            "Bash(gh api *mergePullRequest*)",
            "Bash(gh api *enablePullRequestAutoMerge*)",
        ] {
            assert!(rules.iter().any(|r| r == needle), "missing {needle}: {rules:?}");
        }
        assert!(!rules.iter().any(|r| r == "Bash(git push * main)"), "{rules:?}");
        assert!(!rules.iter().any(|r| r == "Bash(git -c * push * main)"), "{rules:?}");
        assert!(!rules.iter().any(|r| r == "Bash(git --no-pager push * main)"), "{rules:?}");
        // The merge path alone is a query; no rule may refuse it whatever the method.
        assert!(!rules.iter().any(|r| r == "Bash(gh api *pulls/*/merge)"), "{rules:?}");
        assert!(!rules.iter().any(|r| r == "Bash(gh api *pulls/*/merge *)"), "{rules:?}");
        let mut unique = rules.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), rules.len(), "a rule is listed twice: {rules:?}");
    }

    #[test]
    fn a_shape_covers_the_whole_command() {
        assert!(glob_matches("gh pr merge *", "gh pr merge"));
        assert!(glob_matches("gh pr merge *", "gh pr merge 12"));
        assert!(!glob_matches("gh pr merge *", "gh pr merged"));
        assert!(!glob_matches("gh pr merge *", "echo gh pr merge 12"));
        assert!(glob_matches("git push * develop", "git push origin develop"));
        assert!(!glob_matches("git push * develop", "git push origin develop --force"));
        assert!(!glob_matches("git push * develop", "git push develop"));
        assert!(glob_matches("git push * develop *", "git push origin develop --force"));
        assert!(!glob_matches("git push * develop *", "git push origin develop"));
        assert!(glob_matches("exact", "exact"));
        assert!(!glob_matches("exact", "exact more"));
    }

    #[test]
    fn the_instructions_say_who_merges_and_name_the_one_marker_that_asks() {
        let text = instructions();
        assert!(text.contains("owner"), "{text}");
        assert!(text.contains("gh pr merge"), "{text}");
        let marker = format!("[{}:", crate::bot::merge_request::MARKER);
        assert!(text.contains(&marker), "the way to ask for a merge is not taught:\n{text}");
        assert_eq!(text.matches("[KAGE_").count(), 1, "names a marker that does not exist:\n{text}");
        // What the agent writes is what kage reads.
        let example = text.split('`').find(|part| part.starts_with(&marker)).expect("the marker as code");
        let written = example.replace("<號>", "12").replace("<owner/name>", "example/project");
        let (_, asks, rejects) = crate::bot::merge_request::extract_markers(&written);
        assert!(rejects.is_empty(), "{rejects:?}");
        assert_eq!(asks.len(), 1, "{written}");
        assert!(text.ends_with("\n\n"), "shared rules are separated by a blank line");
    }

    /// Naming the repository before the subcommand is refused only when the
    /// subcommand is the next word. A later argument that merely contains
    /// the word is an ordinary command.
    #[test]
    fn a_repository_named_before_the_subcommand_is_one_word() {
        for command in [
            "gh pr -R example/project create --title 'fix merge conflicts' --body-file /tmp/body.md",
            "gh pr -R example/project create --title fix merge conflicts",
            "gh pr --repo example/project comment 12 --body 'ready to merge now'",
            "gh pr --repo=example/project edit 12 --title 'merge the two lists'",
            "gh -R example/project issue create --title 'pr merge order'",
            "gh --repo example/project issue comment 3 --body 'see pr merge notes'",
            // The repository looked up on the spot is still one word.
            "gh pr -R \"$(gh repo view --json nameWithOwner -q .nameWithOwner)\" create --title 'fix merge conflicts'",
            "gh pr --repo \"$REPO\" comment 12 --body 'ready to merge now'",
            "gh -R `gh repo view --json nameWithOwner -q .nameWithOwner` issue create --title 'pr merge order'",
        ] {
            assert_eq!(refused(command), None, "{command}");
        }
        for command in [
            "gh pr -R example/project merge 12 --merge",
            "gh pr -Rexample/project merge 12",
            "gh pr -R example/project merge",
            "gh pr --repo example/project merge 12",
            "gh pr --repo=example/project merge 12 --squash",
            "gh -R example/project pr merge 12",
            "gh --repo=example/project pr merge 12 --auto",
            "gh pr -R 'example/project' merge 12",
            // The repository looked up on the spot: one argument to the
            // shell, with spaces inside.
            "gh pr -R \"$(gh repo view --json nameWithOwner -q .nameWithOwner)\" merge 12 --merge",
            "gh pr -R $(gh repo view --json nameWithOwner -q .nameWithOwner) merge 12",
            "gh pr --repo \"$REPO\" merge 12",
            "gh pr --repo=\"${REPO}\" merge 12 --squash",
            "gh pr -R `gh repo view --json nameWithOwner -q .nameWithOwner` merge 12 --merge",
            "gh -R \"$(gh repo view --json nameWithOwner -q .nameWithOwner)\" pr merge 12",
            "gh --repo \"$(git config --get remote.origin.url | sed 's/.*github.com.//')\" pr merge 12 --auto",
        ] {
            assert_eq!(refused(command), Some(Controlled::Merge), "{command}");
        }
        // A substitution that nothing closes (a quoted parenthesis inside it
        // was taken off with its quotes): where the value ends cannot be
        // told, so the wider reading decides.
        for text in [
            "gh pr -R $(gh repo view -q .name|sub(() merge 12",
            "gh pr -R `gh repo view -q .name merge 12",
        ] {
            assert!(glob_matches("gh pr -R{w} merge *", text), "{text}");
        }
        assert!(!glob_matches("gh pr -R{w} merge *", "gh pr -R $(gh repo view -q .name|sub(() view 12"));
    }

    /// Options of `git` itself in front of the subcommand change nothing
    /// about what a push pushes.
    #[test]
    fn options_of_git_itself_in_front_of_push_hide_nothing() {
        for command in [
            "git --no-pager push origin HEAD:develop",
            "git -P push origin develop",
            "git -p push origin develop --force-with-lease",
            "git --no-pager -c user.name=bot push origin develop",
            "git -c user.name=bot --no-pager push origin +develop",
            "git --literal-pathspecs --no-replace-objects push origin refs/heads/develop",
            "git --no-optional-locks push -u origin feat/thing:develop",
            "git \"--literal-pathspecs\" push origin develop",
            "git '--no-optional-locks' -c user.name=bot push origin HEAD:develop",
            "git --namespace=fork push origin develop",
            "git --namespace fork push origin develop",
            "git --git-dir=/work/project/.git push origin develop",
            "git --git-dir /work/project/.git --work-tree /work/project push origin HEAD:develop",
            "git --no-pager -C /work/project push origin develop",
            "bash -lc 'git --no-pager push origin HEAD:develop'",
            "cd /work/project && git --no-pager push origin HEAD:develop 2>&1 | tail -3",
            // Pointed at another folder, `main` is on the list too.
            "git --no-pager -C /work/project push origin main",
            "git -C /work/project --no-pager push origin HEAD:main",
            "git --git-dir=/work/project/.git push origin main",
            "git --work-tree /work/project --git-dir /work/project/.git push origin HEAD:main",
            "git -c user.name=bot --git-dir=\"/work/my project/.git\" push origin +main",
        ] {
            assert_eq!(refused(command), Some(Controlled::Push), "{command}");
        }
        for command in [
            // An agent's own notes, synced from the folder the shell is in.
            "git --no-pager push origin main",
            "git -P -c user.name=bot push origin HEAD:main",
            "git --no-pager push -u origin feat/thing",
            "git --no-pager push origin feature/develop-x",
            "git --no-pager log --oneline origin/develop",
            "git --no-pager diff develop",
            "git -P commit -m \"push to develop\"",
            "git --git-dir=/work/project/.git log develop",
            // Another subcommand whose arguments mention a push.
            "git --no-pager -c user.name=bot log --grep='direct push to develop'",
            "git --no-pager --git-dir=/work/project/.git log --grep 'push origin main'",
            "git -P -c user.name=bot commit -m \"docs: git push origin develop is refused\"",
            "git --no-pager -C /work/project fetch origin develop",
            "git -c user.name=bot",
            "git --no-pager",
        ] {
            assert_eq!(refused(command), None, "{command}");
        }
        assert_eq!(without_git_options("git push origin develop"), "git push origin develop");
        assert_eq!(without_git_options("git -c a=b -C /x push origin main"), "git -c a=b -C /x push origin main");
        assert_eq!(without_git_options("gh --no-pager pr list"), "gh --no-pager pr list");
        assert_eq!(without_git_options("git --no-pager -c a=b push"), "git -c a=b push");
        assert_eq!(without_git_options("git --git-dir=/x/.git push"), "git -C /x/.git push");
        assert_eq!(without_git_options("git --no-pager 'push' origin"), "git 'push' origin");
        for kept in ["git --no-pager log --grep push", "git --git-dir=/x/.git status", "git --no-pager"] {
            assert_eq!(without_git_options(kept), kept);
        }
    }

    /// A CLI's deny rules cannot say "one word": it gets `*` there, never the
    /// notation itself, and only an option's value is ever written that way.
    #[test]
    fn one_word_is_kages_own_reading_and_a_star_in_the_deny_rules() {
        let with_word: Vec<&Shape> = shapes().iter().filter(|s| s.glob.contains(ONE_WORD)).collect();
        assert_eq!(with_word.len(), 4, "the four ways of naming the repository first");
        for shape in &with_word {
            let (before, _) = shape.glob.split_once(ONE_WORD).unwrap();
            assert!(!before.contains('*'), "{}", shape.glob);
            assert_eq!(shape.glob.matches(ONE_WORD).count(), 1, "{}", shape.glob);
        }
        let rules = deny_rules_for_bash_tool();
        assert!(rules.iter().all(|r| !r.contains('{')), "{rules:?}");
        for must in ["Bash(gh pr -R* merge *)", "Bash(gh --repo* pr merge *)"] {
            assert!(rules.iter().any(|r| r == must), "{must}");
        }
    }
}

#[cfg(test)]
#[path = "merge_lock_generated_tests.rs"]
mod generated_tests;
