
use kage::bot::dispatcher::DispatchError;
use kage::bot::failure_text::{install_global, ledger_path};
use kage::bot::pipeline::{describe_turn_failure, PipelineError};

fn unexplained() -> PipelineError {
    PipelineError::Dispatch(DispatchError::Backend {
        agent: "旅遊".into(),
        message: "ActiveTurnNotSteerable(Compact)".into(),
    })
}

fn lines(path: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn the_installed_ledger_is_where_a_failed_turn_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = ledger_path(dir.path());

    let before = describe_turn_failure(&unexplained());
    assert!(before.contains("沒能記進") && !before.contains("已經把它記進"), "{before}");
    assert!(lines(&path).is_empty(), "nothing is installed yet, nothing may be written");

    // 開機時設定一次之後，失敗回合就寫進那個資料夾底下。
    install_global(dir.path());
    let after = describe_turn_failure(&unexplained());
    assert!(after.contains("已經把它記進"), "{after}");
    let written = lines(&path);
    assert_eq!(written.len(), 1, "one failed turn, one line: {written:?}");
    assert!(written[0].contains("ActiveTurnNotSteerable(Compact)"), "{written:?}");

    // 第二次設定不會把帳本搬走（開機只設一次；重複呼叫不能讓紀錄分散兩處）。
    let other = tempfile::tempdir().unwrap();
    install_global(other.path());
    describe_turn_failure(&unexplained());
    assert_eq!(lines(&path).len(), 2, "still the first ledger");
    assert!(lines(&ledger_path(other.path())).is_empty(), "a second install must not move it");
}
