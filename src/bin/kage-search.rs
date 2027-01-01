//! Search the memory repository the current directory is in. Reads files and
//! the index kept beside the data directory; optionally encodes the query offline,
//! and does not start the bot.

// The search reads the conversation-log paths from the same list the service
// uses; both source files are compiled into this command as they are.
#[path = "../kokoro/repo_files.rs"]
#[allow(dead_code, missing_docs)]
mod repo_files_source;
mod kokoro {
    pub(crate) use super::repo_files_source as repo_files;
}
#[path = "../memsearch/mod.rs"]
#[allow(dead_code, missing_docs)]
mod memsearch;

use std::io::Write;

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args_os().skip(1).map(|arg| arg.to_string_lossy().into_owned()).collect();
    let Ok(cwd) = std::env::current_dir() else {
        eprintln!("kage-search: cannot read the current directory");
        return std::process::ExitCode::from(2);
    };
    let data_dir = std::env::var_os(memsearch::command::DATA_DIR_ENV).map(std::path::PathBuf::from);
    let out = memsearch::command::run(&args, &cwd, data_dir.as_deref(), Some(&std::env::temp_dir()));
    // A closed pipe (`| head`) is not an error worth a panic.
    let _ = std::io::stdout().write_all(out.text.as_bytes());
    if !out.error.is_empty() {
        let _ = writeln!(std::io::stderr(), "{}", out.error);
    }
    std::process::ExitCode::from(out.code)
}
