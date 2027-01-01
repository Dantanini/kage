//! Classify command-line arguments without opening a data directory or a connection.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Serve,
    InitAgent,
    Eval,
    Backup,
    Help,
    Version,
    Invalid,
}

pub(crate) fn parse(args: &[String]) -> Command {
    match args {
        [] => Command::Serve,
        [flag] if matches!(flag.as_str(), "--version" | "-V") => Command::Version,
        [flag] if matches!(flag.as_str(), "--help" | "-h") => Command::Help,
        [name, ..] => match name.as_str() {
            "init-agent" => Command::InitAgent,
            "eval" => Command::Eval,
            "backup" => Command::Backup,
            _ => Command::Invalid,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::Command::*;

    fn classify(args: &[&str]) -> super::Command {
        super::parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn only_no_arguments_select_the_service() {
        assert_eq!(classify(&[]), Serve);
        for arg in ["--version", "-V"] {
            assert_eq!(classify(&[arg]), Version);
        }
        for arg in ["--help", "-h"] {
            assert_eq!(classify(&[arg]), Help);
        }
        for args in [
            &["init-agnet"][..],
            &["--"],
            &[""],
            &["--version", "other"],
            &["--unknown"],
            &["--help", "other"],
            &["serve"],
            &["--validate"],
        ] {
            assert_eq!(classify(args), Invalid);
        }
    }

    #[test]
    fn retain_documented_subcommands() {
        assert_eq!(classify(&["init-agent", "sample", "owner"]), InitAgent);
        assert_eq!(classify(&["eval", "all"]), Eval);
        assert_eq!(classify(&["backup"]), Backup);
        assert_eq!(classify(&["backup", "target-dir"]), Backup);
    }

    #[test]
    fn main_only_calls_run_in_service_arm() {
        let source = include_str!("main.rs");
        let main = source
            .split("async fn main()")
            .nth(1)
            .unwrap()
            .split("\n}")
            .next()
            .unwrap();
        let code = main
            .lines()
            .filter(|s| !s.trim_start().starts_with("//"))
            .collect::<String>()
            .split_whitespace()
            .collect::<String>();
        let call = ["run()", ".await"].concat();
        assert_eq!(code.matches(&call).count(), 1);
        for required in [
            ["matchcli::parse(", "&args){"].concat(),
            ["Command::Serve=>match", &call].concat(),
            [
                "Command::Version=>{",
                r#"println!("kagev{}",env!("KAGE_BUILD_LABEL"));"#,
            ]
            .concat(),
            ["Command::Invalid=>{", "eprintln!"].concat(),
            ["ExitCode::from(2)}", "Command::InitAgent"].concat(),
        ] {
            assert!(code.contains(&required), "missing {required}");
        }
    }
}
