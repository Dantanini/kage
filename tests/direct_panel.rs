// Verify the production wiring, independently of the handler unit tests.
fn code(file: &'static str) -> String {
    file.split("#[cfg(test)]")
        .next()
        .unwrap()
        .lines()
        .map(|s| s.split("//").next().unwrap().trim())
        .collect::<String>()
}

#[test]
fn panel_runs_before_menu_prompts_and_outside_model_turns() {
    let src = code(include_str!("../src/bot/teloxide_runner.rs"));
    let render = src
        .split_once("async fn handle_menu_command(")
        .unwrap()
        .1
        .split_once("::menu::load_menu(")
        .unwrap()
        .0;
    let start = ["direct_panel::", "open("].concat();
    assert!(
        render.contains(&start),
        "render must hand off before loading ordinary menus"
    );
    let click = src.split_once("async fn handle_callback_query(").unwrap().1;
    let branch = click
        .split_once("is_registered_user(")
        .unwrap()
        .1
        .split_once("::menu::MenuCallback::from_data(")
        .unwrap()
        .0;
    let dispatch = ["direct_panel::", "press("].concat();
    assert!(branch.contains(&dispatch));
    assert!(
        branch
            .split_once(&dispatch)
            .unwrap()
            .1
            .starts_with("&bot, &services, &q).await;return Ok(());")
    );
    let panel = code(include_str!("../src/bot/teloxide_runner/direct_panel.rs"));
    for forbidden in [
        ".dispatcher",
        "acquire_command(",
        "thread_lock(",
        "load_menu(",
    ] {
        assert!(!panel.contains(forbidden));
    }
}

#[test]
fn press_dispatches_once_through_the_claimed_panel() {
    let panel = code(include_str!("../src/bot/teloxide_runner/direct_panel.rs"));
    let press = panel.split_once("async fn press(").unwrap().1;
    let call = ["p.", "invoke(", "&s.data_dir, ", "&role, &action)"].concat();
    assert!(press.contains(&call), "use the verified panel and action");
    assert_eq!(press.matches(".invoke(").count(), 1);
    assert!(press.find("claim(s, q)").unwrap() < press.find(&call).unwrap());
}
