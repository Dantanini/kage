use super::*;

use std::sync::atomic::{AtomicUsize, Ordering};

const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
const NEXT: &str = "89abcdef0123456789abcdef0123456789abcdef";

fn t0() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap().with_timezone(&Utc)
}

fn facts(pr: u64) -> PrFacts {
    PrFacts {
        number: pr,
        title: "feat(reports): add a weekly table".into(),
        state: "OPEN".into(),
        base: "develop".into(),
        branch: "feat/weekly-table".into(),
        head: HEAD.into(),
        draft: false,
        url: format!("https://example.invalid/example/project/pull/{pr}"),
    }
}

fn asker(agent: &str) -> Asker<'_> {
    Asker { agent, role: "owner", user_id: Some(11) }
}

fn allowed() -> Vec<String> {
    vec!["example/project".to_string()]
}

/// A lookup that gives these answers in order, and the last one from then on.
fn answers(list: Vec<Result<PrFacts, String>>) -> impl Fn(String, u64) -> std::future::Ready<Result<PrFacts, String>> {
    let left = std::sync::Mutex::new(std::collections::VecDeque::from(list));
    move |_, _| {
        let mut left = left.lock().unwrap();
        let next = if left.len() > 1 { left.pop_front().unwrap() } else { left[0].clone() };
        std::future::ready(next)
    }
}

fn merged(pr: u64) -> PrFacts {
    PrFacts { state: "MERGED".into(), ..facts(pr) }
}

/// A request whose card is in the chat.
fn kept(list: &mut Vec<MergeRequest>, agent: &str, pr: u64) -> MergeRequest {
    let r = register_in(list, asker(agent), "example/project", &facts(pr), t0()).expect("kept");
    assert!(!r.posted, "a request is kept before its card is posted");
    posted_in(list, &r.id);
    list.iter().find(|x| x.id == r.id).cloned().unwrap()
}

/// Shipped source of a file: the part before its tests, comments removed.
fn production(src: &str) -> String {
    let cut = src.find(&["#[cfg", "(test)]"].concat()).unwrap_or(src.len());
    src[..cut]
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn fn_body<'a>(src: &'a str, sig: &str) -> &'a str {
    let f = &src[src.find(sig).unwrap_or_else(|| panic!("{sig} exists"))..];
    &f[..f[1..].find("\n}\n").map(|i| i + 1).unwrap_or(f.len())]
}

// ---- the marker -------------------------------------------------------------

#[test]
fn a_marker_alone_on_a_line_is_taken_out() {
    let (text, asks, rejects) =
        extract_markers("PR 準備好了。\n[KAGE_MERGE: pr=12, repo=example/project]\n按了才會合併。");
    assert_eq!(text, "PR 準備好了。\n按了才會合併。");
    assert_eq!(asks, vec![Ask { pr: 12, repo: Some("example/project".into()) }]);
    assert!(rejects.is_empty(), "{rejects:?}");
}

#[test]
fn the_repository_may_be_left_out_and_the_number_may_carry_a_hash() {
    let (_, asks, rejects) = extract_markers("  [KAGE_MERGE: pr=#7]  ");
    assert_eq!(asks, vec![Ask { pr: 7, repo: None }]);
    assert!(rejects.is_empty(), "{rejects:?}");
}

#[test]
fn a_mention_inside_a_sentence_is_left_alone() {
    let src = "你可以寫 [KAGE_MERGE: pr=12] 這樣的行";
    let (text, asks, rejects) = extract_markers(src);
    assert_eq!(text, src);
    assert!(asks.is_empty() && rejects.is_empty());
}

#[test]
fn a_marker_that_cannot_be_read_comes_off_with_its_reason() {
    for (line, why) in [
        ("[KAGE_MERGE: repo=example/project]", "沒有寫 pr="),
        ("[KAGE_MERGE: pr=twelve]", "PR 號碼"),
        ("[KAGE_MERGE: pr=0]", "PR 號碼"),
        ("[KAGE_MERGE: pr=12, repo=project]", "owner/name"),
        ("[KAGE_MERGE: pr=12, repo=--admin/x]", "owner/name"),
        ("[KAGE_MERGE: pr=12, repo=../x/y]", "owner/name"),
        ("[KAGE_MERGE: pr=12, method=squash]", "沒有「method」這個欄位"),
        ("[KAGE_MERGE: 12]", "看不懂"),
    ] {
        let (text, asks, rejects) = extract_markers(&format!("前文。\n{line}"));
        assert_eq!(text, "前文。", "{line}");
        assert!(asks.is_empty(), "{line}: {asks:?}");
        assert_eq!(rejects.len(), 1, "{line}");
        assert!(rejects[0].contains(why), "{line}: {}", rejects[0]);
    }
}

#[test]
fn one_reply_asks_for_one_merge() {
    let (_, asks, rejects) = extract_markers("[KAGE_MERGE: pr=12]\n[KAGE_MERGE: pr=13]");
    assert_eq!(asks, vec![Ask { pr: 12, repo: None }]);
    assert_eq!(rejects, vec!["一則回覆最多請求合併一支".to_string()]);
}

// ---- which repository -------------------------------------------------------

#[test]
fn an_empty_list_turns_the_feature_off() {
    for asked in [None, Some("example/project")] {
        let why = resolve_repo(&[], asked).unwrap_err();
        assert!(why.contains("沒有開放"), "{why}");
    }
    assert_eq!(Settings::default().repos, Vec::<String>::new(), "off unless configured");
}

#[test]
fn only_a_listed_repository_is_accepted() {
    let list = vec!["Example/Project".to_string(), "example/other".to_string()];
    assert_eq!(resolve_repo(&list, Some("example/project")).unwrap(), "Example/Project");
    assert!(resolve_repo(&list, Some("example/elsewhere")).unwrap_err().contains("不在"));
    assert!(resolve_repo(&list, None).unwrap_err().contains("repo="), "two listed: must be named");
    assert_eq!(resolve_repo(&allowed(), None).unwrap(), "example/project", "one listed: may be left out");
}

#[test]
fn settings_are_read_from_yaml_and_unknown_keys_are_refused() {
    let s: Settings = serde_yaml::from_str("repos:\n  - example/project\n").unwrap();
    assert_eq!(s.repos, allowed());
    assert!(serde_yaml::from_str::<Settings>("repo: example/project\n").is_err());
}

// ---- what may be merged -----------------------------------------------------

#[test]
fn only_an_open_ready_pull_request_into_the_target_branch_is_mergeable() {
    assert_eq!(not_mergeable_reason(12, &facts(12)), None);
    let closed = PrFacts { state: "CLOSED".into(), ..facts(12) };
    let merged = PrFacts { state: "MERGED".into(), ..facts(12) };
    let to_main = PrFacts { base: "main".into(), ..facts(12) };
    let to_other = PrFacts { base: "feat/base".into(), ..facts(12) };
    let draft = PrFacts { draft: true, ..facts(12) };
    let no_head = PrFacts { head: "".into(), ..facts(12) };
    let odd_head = PrFacts { head: "--admin".into(), ..facts(12) };
    for (f, why) in [
        (&closed, "不是開著的"),
        (&merged, "不是開著的"),
        (&to_main, "只合併開到 develop"),
        (&to_other, "只合併開到 develop"),
        (&draft, "草稿"),
        (&no_head, "最新提交"),
        (&odd_head, "最新提交"),
    ] {
        let got = not_mergeable_reason(12, f).unwrap_or_else(|| panic!("{f:?} passed"));
        assert!(got.contains(why), "{got}");
    }
    assert!(not_mergeable_reason(13, &facts(12)).unwrap().contains("不是 #13"));
}

#[test]
fn the_facts_are_read_from_what_the_cli_prints() {
    let json = format!(
        r#"{{"baseRefName":"develop","headRefName":"feat/x","headRefOid":"{HEAD}","isDraft":false,"number":12,"state":"OPEN","title":"feat: x","url":"https://example.invalid/p/12"}}"#
    );
    let f = parse_facts(&json).unwrap();
    assert_eq!((f.number, f.base.as_str(), f.head.as_str(), f.draft), (12, "develop", HEAD, false));
    assert_eq!(parse_facts("not json"), None);
    assert_eq!(parse_facts(r#"{"number":12}"#), None, "a reply without state, base and head is not facts");
    let fields = view_args("example/project", 12);
    assert_eq!(&fields[..6], ["pr", "view", "12", "--repo", "example/project", "--json"]);
    for field in ["state", "baseRefName", "headRefOid", "isDraft"] {
        assert!(fields[6].split(',').any(|f| f == field), "{field} is not asked for");
    }
}

// ---- the merge itself -------------------------------------------------------

#[test]
fn the_merge_is_a_merge_commit_pinned_to_the_cards_commit() {
    let mut list = Vec::new();
    let r = kept(&mut list, "hub", 12);
    assert_eq!(
        merge_args(&r),
        ["pr", "merge", "12", "--repo", "example/project", "--merge", "--match-head-commit", HEAD]
    );
}

#[tokio::test]
async fn a_confirmed_request_is_looked_up_again_and_then_merged() {
    let mut list = Vec::new();
    let r = kept(&mut list, "hub", 12);
    let ran = std::sync::Mutex::new(Vec::<Vec<String>>::new());
    let looked = AtomicUsize::new(0);
    let out = carry_out_with(
        &allowed(),
        &r,
        "Robin",
        |repo, pr| {
            assert_eq!((repo.as_str(), pr), ("example/project", 12));
            // Open before the merge, merged when asked again after it.
            let nth = looked.fetch_add(1, Ordering::SeqCst);
            async move { Ok(if nth == 0 { facts(12) } else { merged(12) }) }
        },
        |args| {
            ran.lock().unwrap().push(args);
            async { Ok(String::new()) }
        },
    )
    .await;
    assert_eq!(looked.load(Ordering::SeqCst), 2, "read before the merge and again after it");
    assert_eq!(out.status, Status::Merged { by: "Robin".into() });
    assert!(out.text.contains("已合併") && out.text.contains("example/project#12"), "{}", out.text);
    assert_eq!(*ran.lock().unwrap(), vec![merge_args(&r)], "exactly one merge, with the pinned arguments");
}

#[tokio::test]
async fn nothing_is_merged_when_the_pull_request_is_no_longer_what_the_card_showed() {
    let mut list = Vec::new();
    let r = kept(&mut list, "hub", 12);
    let moved = PrFacts { head: NEXT.into(), ..facts(12) };
    let retargeted = PrFacts { base: "main".into(), ..facts(12) };
    let closed = PrFacts { state: "MERGED".into(), ..facts(12) };
    let draft = PrFacts { draft: true, ..facts(12) };
    for (now_facts, why) in [(moved, "新的提交"), (retargeted, "develop"), (closed, "不是開著的"), (draft, "草稿")] {
        let ran = AtomicUsize::new(0);
        let out = carry_out_with(
            &allowed(),
            &r,
            "Robin",
            answers(vec![Ok(now_facts)]),
            |_| {
                ran.fetch_add(1, Ordering::SeqCst);
                async { Ok(String::new()) }
            },
        )
        .await;
        assert_eq!(ran.load(Ordering::SeqCst), 0, "merged anyway: {why}");
        assert!(matches!(&out.status, Status::Void { why: w } if w.contains(why)), "{:?}", out.status);
        assert!(out.text.contains("沒有合併"), "{}", out.text);
    }
}

#[tokio::test]
async fn nothing_is_merged_when_the_repository_left_the_list_or_the_lookup_failed() {
    let mut list = Vec::new();
    let r = kept(&mut list, "hub", 12);
    let ran = AtomicUsize::new(0);
    let looked = AtomicUsize::new(0);
    let run = |_: Vec<String>| {
        ran.fetch_add(1, Ordering::SeqCst);
        async { Ok(String::new()) }
    };
    let out = carry_out_with(
        &["example/other".to_string()],
        &r,
        "Robin",
        |_, _| {
            looked.fetch_add(1, Ordering::SeqCst);
            async { Ok(facts(12)) }
        },
        run,
    )
    .await;
    assert!(matches!(out.status, Status::Void { .. }), "{:?}", out.status);
    assert_eq!(looked.load(Ordering::SeqCst), 0, "an unlisted repository is not even looked up");
    let out = carry_out_with(&[], &r, "Robin", answers(vec![Ok(facts(12))]), run).await;
    assert!(matches!(out.status, Status::Void { .. }), "the feature was turned off: {:?}", out.status);
    let out =
        carry_out_with(&allowed(), &r, "Robin", answers(vec![Err("network down".to_string())]), run).await;
    assert!(matches!(&out.status, Status::Failed { why, .. } if why.contains("network down")), "{:?}", out.status);
    assert_eq!(ran.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_merge_that_fails_is_reported_as_failed() {
    let mut list = Vec::new();
    let r = kept(&mut list, "hub", 12);
    let out = carry_out_with(
        &allowed(),
        &r,
        "Robin",
        answers(vec![Ok(facts(12))]),
        |_| async { Err("head branch was modified".to_string()) },
    )
    .await;
    assert!(matches!(&out.status, Status::Failed { by, why } if by == "Robin" && why.contains("modified")));
    assert!(out.text.contains("沒有合併成功"), "{}", out.text);
}

/// What `gh` printed is not the last word. The pull request is read again
/// after the merge was sent, and the card says only what GitHub then shows.
#[tokio::test]
async fn the_result_is_what_github_shows_after_the_merge_was_sent() {
    let mut list = Vec::new();
    let r = kept(&mut list, "hub", 12);
    let ok = |_: Vec<String>| async { Ok(String::new()) };
    let timed_out = |_: Vec<String>| async { Err("gh 超過 90 秒沒有回應".to_string()) };

    // Accepted, but still open: queued behind checks. Not "merged".
    let out = carry_out_with(&allowed(), &r, "Robin", answers(vec![Ok(facts(12))]), ok).await;
    assert!(matches!(&out.status, Status::Unknown { by, why } if by == "Robin" && why.contains("OPEN")), "{:?}", out.status);
    assert!(out.text.contains("PR 頁面確認") && !out.text.contains("已合併進"), "{}", out.text);

    // The reply was lost, but GitHub merged it. Not "failed".
    let out =
        carry_out_with(&allowed(), &r, "Robin", answers(vec![Ok(facts(12)), Ok(merged(12))]), timed_out).await;
    assert_eq!(out.status, Status::Merged { by: "Robin".into() });
    assert!(out.text.contains("已合併"), "{}", out.text);

    // Sent, and GitHub could not be asked afterwards: not claimed either way.
    let gone = || answers(vec![Ok(facts(12)), Err("network down".to_string())]);
    let out = carry_out_with(&allowed(), &r, "Robin", gone(), ok).await;
    assert!(matches!(&out.status, Status::Unknown { why, .. } if why.contains("network down")), "{:?}", out.status);
    let out = carry_out_with(&allowed(), &r, "Robin", gone(), timed_out).await;
    assert!(
        matches!(&out.status, Status::Unknown { why, .. } if why.contains("90 秒") && why.contains("network down")),
        "{:?}",
        out.status
    );
    assert!(out.text.contains("PR 頁面確認"), "{}", out.text);
}

// ---- keeping requests -------------------------------------------------------

/// Asking again always gives a fresh card. The card before it stays
/// pressable until the new one is in the chat, and is voided then — for the
/// same commit and for a newer one.
#[test]
fn asking_again_replaces_the_card_once_the_new_one_is_posted() {
    let mut list = Vec::new();
    let first = kept(&mut list, "hub", 12);
    posted_in(&mut list, &first.id);
    let again = register_in(&mut list, asker("hub"), "example/project", &facts(12), t0()).expect("a fresh card");
    assert_ne!(again.id, first.id);
    let status = |list: &[MergeRequest], id: &str| list.iter().find(|r| r.id == id).unwrap().status.clone();
    assert_eq!(status(&list, &first.id), Status::Pending, "the only card in the chat was voided before the new one was posted");
    posted_in(&mut list, &again.id);
    assert!(matches!(status(&list, &first.id), Status::Void { .. }), "{:?}", status(&list, &first.id));
    assert_eq!(status(&list, &again.id), Status::Pending, "the card just posted");
    let moved = PrFacts { head: NEXT.into(), ..facts(12) };
    let third = register_in(&mut list, asker("hub"), "example/project", &moved, t0()).unwrap();
    assert_eq!(third.head, NEXT);
    posted_in(&mut list, &third.id);
    for older in [&first, &again] {
        assert!(matches!(status(&list, &older.id), Status::Void { .. }), "the older card must not merge");
        assert_eq!(take_for_confirm_in(&mut list, &older.id, "Robin", t0()), Err(PressRefusal::AlreadyHandled));
    }
    let waiting = list.iter().filter(|r| r.status == Status::Pending).count();
    assert_eq!(waiting, 1, "one card per pull request");
    // Another pull request, or the same number elsewhere, is its own card.
    let other = kept(&mut list, "hub", 13);
    posted_in(&mut list, &other.id);
    let elsewhere = register_in(&mut list, asker("hub"), "example/other", &facts(12), t0()).unwrap();
    posted_in(&mut list, &elsewhere.id);
    assert_eq!(status(&list, &third.id), Status::Pending);
    assert_eq!(status(&list, &other.id), Status::Pending);
    // A card that was answered is not touched by a later one.
    take_for_confirm_in(&mut list, &third.id, "Robin", t0()).unwrap();
    let fourth = register_in(&mut list, asker("hub"), "example/project", &moved, t0()).unwrap();
    posted_in(&mut list, &fourth.id);
    assert_eq!(status(&list, &third.id), Status::Confirmed { by: "Robin".into() });
    // An id that is not kept voids nothing.
    let before = list.clone();
    posted_in(&mut list, "no-such-id");
    assert_eq!(list, before);
}

/// Two requests for one pull request kept before either card is posted (two
/// agents, or two turns at once): whichever card is posted first, exactly one
/// can be pressed afterwards — the one asked for last.
#[test]
fn two_cards_posted_in_either_order_leave_one_that_can_be_pressed() {
    for later_first in [false, true] {
        let mut list = Vec::new();
        let earlier = register_in(&mut list, asker("hub"), "example/project", &facts(12), t0()).unwrap();
        let later = register_in(&mut list, asker("notes"), "example/project", &facts(12), t0()).unwrap();
        let order = if later_first { [&later, &earlier] } else { [&earlier, &later] };
        for card in order {
            posted_in(&mut list, &card.id);
        }
        let waiting: Vec<&str> =
            list.iter().filter(|r| r.status == Status::Pending).map(|r| r.id.as_str()).collect();
        assert_eq!(waiting, [later.id.as_str()], "later posted first: {later_first}");
        assert!(take_for_confirm_in(&mut list, &later.id, "Robin", t0()).is_ok());
    }
}

/// The new card never reached the chat: it is forgotten, and the card that
/// is in the chat still merges.
#[test]
fn a_card_that_could_not_be_posted_leaves_the_earlier_card_pressable() {
    let mut list = Vec::new();
    let first = kept(&mut list, "hub", 12);
    posted_in(&mut list, &first.id);
    let lost = register_in(&mut list, asker("hub"), "example/project", &facts(12), t0()).unwrap();
    // What the sender does when Telegram refuses the card.
    list.retain(|r| r.id != lost.id);
    let taken = take_for_confirm_in(&mut list, &first.id, "Robin", t0()).expect("the card in the chat still works");
    assert_eq!(taken.status, Status::Confirmed { by: "Robin".into() });
    assert_eq!(take_for_confirm_in(&mut list, &lost.id, "Robin", t0()), Err(PressRefusal::NotFound));
}

/// A request refused for the cap leaves every card as it was, including
/// another agent's card for the same pull request; and replacing one's own
/// card is not counted against the cap.
#[test]
fn a_refused_request_voids_nothing() {
    let mut list = Vec::new();
    for pr in 1..=MAX_PENDING_PER_AGENT as u64 {
        kept(&mut list, "hub", pr);
    }
    let theirs = kept(&mut list, "notes", 12);
    let before = list.clone();
    let refused = register_in(&mut list, asker("hub"), "example/project", &facts(12), t0());
    assert!(refused.unwrap_err().contains("請先處理"));
    assert_eq!(list, before, "a refused request changed the list");
    assert_eq!(list.iter().find(|r| r.id == theirs.id).unwrap().status, Status::Pending);
    // At the cap, asking again for one of its own pull requests still works,
    // before its new card is posted and after.
    let again = register_in(&mut list, asker("hub"), "example/project", &facts(1), t0()).expect("replaces its own");
    assert_eq!(again.pr, 1);
    posted_in(&mut list, &again.id);
    let over = register_in(&mut list, asker("hub"), "example/project", &facts(99), t0());
    assert!(over.unwrap_err().contains("請先處理"), "replacing a card opened a fourth slot");
    assert_eq!(list.iter().filter(|r| r.agent == "hub" && r.status == Status::Pending).count(), MAX_PENDING_PER_AGENT);
}

/// A request whose card never reached the chat (the reply it came with could
/// not be sent) cannot be pressed, so it takes no place: the next request is
/// not refused because of it.
#[test]
fn a_request_whose_card_was_never_posted_takes_no_place() {
    let mut list = Vec::new();
    kept(&mut list, "hub", 1);
    kept(&mut list, "hub", 2);
    let lost = register_in(&mut list, asker("hub"), "example/project", &facts(3), t0()).unwrap();
    assert!(!list.iter().find(|r| r.id == lost.id).unwrap().posted);
    let next = register_in(&mut list, asker("hub"), "example/project", &facts(4), t0()).expect("the lost one is not counted");
    posted_in(&mut list, &next.id);
    assert!(list.iter().find(|r| r.id == next.id).unwrap().posted, "posting is recorded");
    let over = register_in(&mut list, asker("hub"), "example/project", &facts(5), t0());
    assert!(over.unwrap_err().contains("請先處理"), "three cards are in the chat now");
    // A list saved before this field existed reads back as not posted.
    let old = serde_json::to_string(&list[0]).unwrap().replace("\"posted\":true,", "");
    assert!(!old.contains("posted"), "{old}");
    assert!(!serde_json::from_str::<MergeRequest>(&old).unwrap().posted);
}

#[test]
fn an_agent_has_a_few_cards_at_most_and_old_entries_are_dropped() {
    let mut list = Vec::new();
    for pr in 1..=MAX_PENDING_PER_AGENT as u64 {
        kept(&mut list, "hub", pr);
    }
    let over = register_in(&mut list, asker("hub"), "example/project", &facts(99), t0());
    assert!(over.unwrap_err().contains("請先處理"));
    assert!(register_in(&mut list, asker("notes"), "example/project", &facts(98), t0()).is_ok(), "per agent");
    // Expired cards do not count, and entries past the keep time are gone.
    let later = t0() + REQUEST_TTL;
    assert!(register_in(&mut list, asker("hub"), "example/project", &facts(99), later).is_ok());
    let much_later = t0() + REQUEST_KEEP + Duration::hours(13);
    register_in(&mut list, asker("hub"), "example/project", &facts(100), much_later).unwrap();
    assert_eq!(list.len(), 1, "{list:?}");
}

#[test]
fn a_request_is_taken_once() {
    let mut list = Vec::new();
    let r = kept(&mut list, "hub", 12);
    let taken = take_for_confirm_in(&mut list, &r.id, "Robin", t0()).unwrap();
    assert_eq!(taken.status, Status::Confirmed { by: "Robin".into() });
    assert_eq!(take_for_confirm_in(&mut list, &r.id, "Robin", t0()), Err(PressRefusal::AlreadyHandled));
    assert_eq!(decline_in(&mut list, &r.id, "Robin", t0()), Err(PressRefusal::AlreadyHandled));
    assert_eq!(take_for_confirm_in(&mut list, "nope", "Robin", t0()), Err(PressRefusal::NotFound));
}

#[test]
fn a_declined_or_expired_request_cannot_be_confirmed() {
    let mut list = Vec::new();
    let a = kept(&mut list, "hub", 12);
    let b = kept(&mut list, "hub", 13);
    assert!(decline_in(&mut list, &a.id, "Robin", t0()).is_ok());
    assert_eq!(take_for_confirm_in(&mut list, &a.id, "Robin", t0()), Err(PressRefusal::AlreadyHandled));
    let just_before = t0() + REQUEST_TTL - Duration::seconds(1);
    let at_ttl = t0() + REQUEST_TTL;
    assert_eq!(take_for_confirm_in(&mut list, &b.id, "Robin", at_ttl), Err(PressRefusal::Expired));
    assert!(take_for_confirm_in(&mut list, &b.id, "Robin", just_before).is_ok());
}

#[test]
fn only_a_confirmed_request_gets_an_ending() {
    let mut list = Vec::new();
    let a = kept(&mut list, "hub", 12);
    conclude_in(&mut list, &a.id, Status::Merged { by: "Robin".into() });
    assert_eq!(list[0].status, Status::Pending, "nobody pressed yet");
    take_for_confirm_in(&mut list, &a.id, "Robin", t0()).unwrap();
    conclude_in(&mut list, &a.id, Status::Merged { by: "Robin".into() });
    assert_eq!(list[0].status, Status::Merged { by: "Robin".into() });
}

/// A second tap on a card being merged, or already showing its result,
/// changes nothing; a card that was replaced or declined says so.
#[test]
fn a_second_tap_does_not_replace_what_the_card_shows() {
    let mut list = Vec::new();
    let r = kept(&mut list, "hub", 12);
    assert_eq!(settled_text(&r), None, "still waiting");
    let taken = take_for_confirm_in(&mut list, &r.id, "Robin", t0()).unwrap();
    assert_eq!(settled_text(&taken), None, "the merge is running: leave the card alone");
    let with = |status: Status| MergeRequest { status, ..r.clone() };
    let merged = settled_text(&with(Status::Merged { by: "Robin".into() })).unwrap();
    assert!(merged.contains("已合併") && merged.contains("example/project#12"), "{merged}");
    let void = settled_text(&with(Status::Void { why: "同一支 PR 有了新的確認卡".into() })).unwrap();
    assert!(void.contains("沒有合併") && void.contains("新的確認卡"), "{void}");
    assert!(settled_text(&with(Status::Declined { by: "Robin".into() })).unwrap().contains("不合併"));
    let failed = settled_text(&with(Status::Failed { by: "Robin".into(), why: "boom".into() })).unwrap();
    assert!(failed.contains("沒有合併成功") && failed.contains("boom"), "{failed}");
    let unknown = settled_text(&with(Status::Unknown { by: "Robin".into(), why: "queued".into() })).unwrap();
    assert!(unknown.contains("PR 頁面確認") && unknown.contains("queued"), "{unknown}");
    // A press that finds nothing, or an expired card, is always answered.
    assert!(refusal_text("no-such-id", PressRefusal::NotFound).unwrap().contains("找不到"));
    assert!(refusal_text("no-such-id", PressRefusal::Expired).unwrap().contains("逾時"));
    assert_eq!(refusal_text("no-such-id", PressRefusal::AlreadyHandled), None);
}

#[test]
fn only_the_owner_may_press() {
    assert!(may_press(true));
    assert!(!may_press(false));
}

#[test]
fn only_the_owners_turn_keeps_a_request() {
    assert!(may_ask(true));
    assert!(!may_ask(false));
    assert!(NOT_THE_OWNERS_TURN.contains("owner"));
}

#[test]
fn the_list_survives_being_written_and_read_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_path(dir.path());
    let mut list = Vec::new();
    let r = kept(&mut list, "hub", 12);
    take_for_confirm_in(&mut list, &r.id, "Robin", t0()).unwrap();
    save_to(&path, &list).unwrap();
    assert_eq!(load_from(&path), list);
    assert!(load_from(&dir.path().join("missing.json")).is_empty());
}

// ---- from a reply to a kept request -----------------------------------------

#[tokio::test]
async fn a_request_is_kept_only_for_a_listed_repository_and_a_mergeable_pull_request() {
    let looked = AtomicUsize::new(0);
    let find = |_: String, pr: u64| {
        looked.fetch_add(1, Ordering::SeqCst);
        async move {
            match pr {
                12 => Ok(facts(12)),
                13 => Ok(PrFacts { base: "main".into(), ..facts(13) }),
                _ => Err(format!("查不到 #{pr}")),
            }
        }
    };
    let ask = |pr, repo: Option<&str>| vec![Ask { pr, repo: repo.map(String::from) }];
    let me = asker("propose-test-agent");

    // Off: nothing is looked up.
    let (made, rejects) = propose_with(&[], me, ask(12, None), t0(), find).await;
    assert!(made.is_empty() && rejects.len() == 1 && rejects[0].contains("沒有開放"), "{rejects:?}");
    // Not listed: nothing is looked up.
    let (made, rejects) = propose_with(&allowed(), me, ask(12, Some("example/elsewhere")), t0(), find).await;
    assert!(made.is_empty() && rejects[0].contains("不在"), "{rejects:?}");
    assert_eq!(looked.load(Ordering::SeqCst), 0);

    // Listed, but into another branch / not found.
    let (made, rejects) = propose_with(&allowed(), me, ask(13, None), t0(), find).await;
    assert!(made.is_empty() && rejects[0].contains("只合併開到 develop"), "{rejects:?}");
    let (made, rejects) = propose_with(&allowed(), me, ask(14, None), t0(), find).await;
    assert!(made.is_empty() && rejects[0].contains("查不到"), "{rejects:?}");

    // Listed and mergeable: kept, with what was read.
    let (made, rejects) = propose_with(&allowed(), me, ask(12, Some("Example/Project")), t0(), find).await;
    assert!(rejects.is_empty(), "{rejects:?}");
    let r = &made[0];
    assert_eq!((r.repo.as_str(), r.pr, r.head.as_str(), r.status.clone()), ("example/project", 12, HEAD, Status::Pending));
    assert_eq!((r.agent.as_str(), r.asker_role.as_str(), r.asker_user_id), ("propose-test-agent", "owner", Some(11)));
    assert_eq!(peek(&r.id).as_ref(), Some(r), "kept in the process-wide list");
    forget(std::slice::from_ref(&r.id));
    assert_eq!(peek(&r.id), None);
}

// ---- the card and its buttons -----------------------------------------------

#[test]
fn the_buttons_round_trip() {
    for cb in [MergeRequestCallback::Confirm("ab12".into()), MergeRequestCallback::Decline("ab12".into())] {
        assert_eq!(MergeRequestCallback::from_data(&cb.to_data()), Some(cb.clone()));
        assert!(cb.to_data().len() < 64);
    }
    for other in ["mr+:", "mr-:", "jp+:ab12", "cal+:ab12", "mr:ab12"] {
        assert_eq!(MergeRequestCallback::from_data(other), None, "{other}");
    }
    assert_eq!(crate::bot::job_proposal::JobProposalCallback::from_data("mr+:ab12"), None);
}

#[test]
fn the_card_says_what_would_be_merged_and_who_may_press() {
    let mut list = Vec::new();
    let r = kept(&mut list, "hub", 12);
    let card = card_text(&r, "Robin");
    for must in ["example/project#12", "feat/weekly-table", "develop", &HEAD[..7], "owner", "Robin", "作廢"] {
        assert!(card.contains(must), "{must} missing:\n{card}");
    }
    assert!(!card.contains(HEAD), "the full commit id is too long for a card");
}

// ---- where it is wired ------------------------------------------------------

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// kage starts `gh` in one place, and nothing but this module calls it.
#[test]
fn gh_is_started_in_one_place_only() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    assert!(files.len() > 50, "the source tree was not found at {}", src.display());
    let starts = [["Command::new(\"", "gh\")"].concat(), ["Command::new(\"", "gh\".into())"].concat()];
    let caller = ["run", "_gh("].concat();
    let mut started_in = Vec::new();
    for file in &files {
        let name = file.strip_prefix(&src).unwrap().to_string_lossy().into_owned();
        if name.ends_with("_tests.rs") {
            continue;
        }
        let code = production(&std::fs::read_to_string(file).unwrap());
        for start in &starts {
            for _ in 0..code.matches(start.as_str()).count() {
                started_in.push(name.clone());
            }
        }
        if name != "bot/merge_request.rs" {
            assert!(!code.contains(&caller), "{name} runs gh through this module's runner");
        }
    }
    assert_eq!(started_in, vec!["bot/merge_request.rs".to_string()]);
}

/// Inside this module the runner has two callers: the lookup, and the merge
/// that only [`carry_out`] reaches.
#[test]
fn the_runner_is_called_for_the_lookup_and_the_merge_only() {
    let code = production(include_str!("merge_request.rs"));
    let call = ["run", "_gh(&"].concat();
    assert_eq!(code.matches(&call).count(), 2, "lookup and merge");
    assert!(fn_body(&code, "pub async fn look_up(").contains(&[call.as_str(), "view_args("].concat()));
    let merge = fn_body(&code, "pub async fn carry_out(");
    assert!(merge.contains(&call), "the merge goes through the one runner");
    assert!(merge.contains(&["conclude(", "&r.id"].concat()), "how it ended is recorded");
    let decided = fn_body(&code, "pub async fn carry_out_with<");
    let stands = decided.find(&["still", "_stands("].concat()).expect("the pull request is checked again");
    let listed = decided.find(&["resolve", "_repo(allowed"].concat()).expect("the list is checked again");
    let runs = decided.find(&["run(", "merge_args(r))"].concat()).expect("the merge arguments are the pinned ones");
    assert!(listed < runs && stands < runs, "both checks come before the merge");
}

#[test]
fn every_turn_a_person_asks_in_takes_the_marker_and_keeps_the_request() {
    let code = production(include_str!("pipeline.rs"));
    let taker = fn_body(&code, "async fn take_merge_requests(");
    let extract = taker.find(&["merge_request::", "extract_markers(text)"].concat()).expect("taken out");
    let owner = taker.find(&["if !crate::bot::merge_request::", "may_ask(asker_is_owner) {"].concat()).expect("who is asking");
    let propose = taker.find(&["merge_request::", "propose(asker"].concat()).expect("kept");
    assert!(extract < owner && owner < propose, "read, then only the owner's turn looks anything up");
    let turned_away = &taker[owner..propose];
    assert!(turned_away.contains("return (Vec::new(),") && turned_away.contains(&["NOT_THE_OWNERS", "_TURN"].concat()));
    // The reason is handed back, never written into the reply: a reply
    // streamed in several messages is not rewritten afterwards.
    assert!(!taker.contains(&["text.push", "_str("].concat()), "the reason is appended to a reply that may already be on screen");
    // Two kinds of turn have a person asking: an agent's own thread, and a
    // topic. Each takes the marker before the shared processor would drop
    // it, says who is asking, and posts the reason with the turn's notices.
    let call = ["= take_merge", "_requests("].concat();
    let process = ["agent_reply::", "process("].concat();
    let calls: Vec<usize> = code.match_indices(&call).map(|(at, _)| at).collect();
    assert_eq!(calls.len(), 2, "the agent turn and the topic turn");
    for at in calls {
        let next_process = code[at..].find(&process).expect("the shared processor comes after");
        assert!(next_process < 1400, "not the processor of the same turn");
        let arguments = &code[at..at + code[at..].find(".await").expect("awaited")];
        assert!(arguments.contains("msg.user_id, asker_is_owner,"), "the turn does not say who is asking: {arguments}");
    }
    assert_eq!(code.matches(&["warnings.extend(", "merge_note);"].concat()).count(), 2, "posted with the turn's notices");
    assert!(code.contains(&["merge_request::", "forget(&ids)"].concat()), "dropped with the turn's other effects");
    assert_eq!(code.matches("merge_requests,\n").count(), 3, "handed on by every reply that can carry one");
    assert!(!code.contains(&["merge_requests: Vec::", "new()"].concat()), "no reply path drops them");
    // Counted against the cap: only cards that are in the chat.
    let request = production(include_str!("merge_request.rs"));
    let register = fn_body(&request, "pub fn register_in(");
    assert!(register.contains("waiting(r) && r.posted && !same(r)"), "a card nobody can press is counted");
}

#[test]
fn the_non_interactive_processor_strips_and_never_keeps() {
    let code = production(include_str!("agent_reply.rs"));
    assert!(code.contains(&["merge_request::", "extract_markers("].concat()), "stripped there");
    assert!(!code.contains(&["merge_request::", "propose"].concat()), "but never kept");
    assert!(!code.contains(&["merge_request::", "look_up"].concat()), "nor looked up");
}

/// An earlier card is voided only after the new one is in the chat: the
/// sender says so in its success branch, and a card that could not be posted
/// is forgotten without voiding anything.
#[test]
fn the_earlier_card_is_voided_only_after_the_new_one_was_posted() {
    let code = production(include_str!("teloxide_runner.rs"));
    let sender = fn_body(&code, "pub(crate) async fn send_merge_requests(");
    let sent = sender.find("match req.await {").expect("the result of posting decides");
    let ok = sender[sent..].find(&["Ok(_) => crate::bot::merge_request::", "posted(&r.id)"].concat()).expect("voided on success");
    let err = sender[sent..].find("Err(e) => {").expect("a failure is handled");
    let forgotten = sender[sent..].find(&["merge_request::", "forget("].concat()).expect("forgotten on failure");
    assert!(ok < err && err < forgotten, "posted on success, forgotten on failure");
    assert_eq!(sender.matches(&["merge_request::", "posted("].concat()).count(), 1);
    // Keeping a request voids nothing by itself.
    let request = production(include_str!("merge_request.rs"));
    let register = fn_body(&request, "pub fn register_in(");
    assert!(!register.contains(&["Status::", "Void"].concat()), "a card is voided before its replacement is posted");
    let store = fn_body(&request, "pub fn posted(");
    assert!(store.contains(&["posted", "_in(&mut s.list, id)"].concat()) && store.contains("s.persist()"));
    assert_eq!(code.matches(&["merge_request::", "posted("].concat()).count(), 1, "only the sender knows a card was posted");
    let pipeline = production(include_str!("pipeline.rs"));
    assert!(!pipeline.contains(&["merge_request::", "posted("].concat()));
}

#[test]
fn the_runner_posts_a_merge_card_wherever_it_posts_job_cards() {
    let code = production(include_str!("teloxide_runner.rs"));
    let job = code.matches(&["send_job", "_proposals("].concat()).count();
    let merge = code.matches(&["send_merge", "_requests("].concat()).count();
    assert!(merge >= 2, "the card sender exists and is used");
    assert_eq!(job, merge, "every place that posts job cards posts merge cards too");
    assert!(code.contains(&["MergeRequestCallback::", "from_data(data)"].concat()), "presses are routed");
}

/// A collection sent on its own after nobody typed for a while has no
/// message to hang its answer on. Why a merge request was not kept travels
/// with the turn's notices, so that path posts them too — read from the same
/// reply its cards come from, through the sender the ordinary path uses.
#[test]
fn the_idle_timeout_path_posts_why_a_merge_request_was_not_kept() {
    let code = production(include_str!("teloxide_runner.rs"));
    let deliver = fn_body(&code, "async fn deliver_sessionless_outcome(");
    let read = deliver
        .find(&["Reply { merge_requests, ", "warnings, .. }"].concat())
        .expect("the notices are read from the reply that carries the cards");
    assert!(deliver.contains("(merge_requests.clone(), warnings.clone())"), "and kept, not dropped");
    let cards = deliver.find(&["send_merge", "_requests(bot,"].concat()).expect("the cards are posted");
    let notices = deliver
        .find(&["post_turn", "_warnings(bot, chat_id, thread_id, anchor, &warnings)"].concat())
        .expect("the notices are posted under the question");
    assert!(read < cards && cards < notices, "read, cards, then the notices");
    assert_eq!(deliver.matches(&["post_turn", "_warnings("].concat()).count(), 1);
    // One sender for both paths.
    let finish = fn_body(&code, "async fn finish_turn(");
    assert!(finish.contains(&["post_turn", "_warnings(bot, chat_id, thread_id, anchor_message_id, warnings)"].concat()));
    let sender = fn_body(&code, "async fn post_turn_warnings(");
    assert!(sender.contains(&["format_reviewer", "_warning(warnings)"].concat()) && sender.contains("bot.send("));
    let shown = crate::bot::teloxide_runner::format_reviewer_warning(&["合併請求沒能提出：沒有開放".to_string()]);
    assert!(shown.is_some_and(|s| s.contains("合併請求沒能提出：沒有開放")));
}

/// The press: who is pressing is decided first; the request is taken before
/// the merge is carried out; and the handler itself never runs `gh`.
#[test]
fn the_click_checks_the_owner_then_takes_the_request_then_merges() {
    let code = production(include_str!("teloxide_runner.rs"));
    let click = fn_body(&code, "async fn handle_merge_request_click(");
    let gate = click
        .find(&["if !mr::may_press(", "is_owner(chat_id, presser, &services))"].concat())
        .expect("only the owner's press counts");
    let refused = &click[gate..];
    let returns = refused.find("return;").expect("anyone else is turned away");
    let decline = click.find(&["mr::", "decline("].concat()).expect("declining");
    let take = click.find(&["mr::", "take_for_confirm("].concat()).expect("taken before merging");
    let merge = click.find(&["mr::", "carry_out(&r"].concat()).expect("merged by kage");
    assert!(gate + returns < decline && gate + returns < take, "the owner check comes before anything is changed");
    assert!(take < merge, "a second press must find the request already taken");
    assert_eq!(click.matches(&["mr::", "carry_out("].concat()).count(), 1);
    assert_eq!(
        click.matches(&["mr::", "refusal_text(&id, refusal)"].concat()).count(),
        2,
        "a press that does not go through never overwrites a card mid-merge"
    );
    assert!(!click.contains(&["refusal", ".message()"].concat()));
    // The result reaches the chat even when the card cannot be edited.
    let after_merge = &click[merge..];
    let edit_failed = after_merge.find(&["if let Err(e) = ", "edited"].concat()).expect("a failed edit is noticed");
    assert!(
        after_merge[edit_failed..].contains(&["bot.send(m.chat.id, ", "outcome.text)"].concat()),
        "the result is posted as its own message instead"
    );
    assert!(!click.contains(&["run", "_gh"].concat()) && !click.contains(&["merge", "_args"].concat()));
}

#[test]
fn the_list_of_repositories_comes_from_config_at_startup() {
    let main = production(include_str!("../main.rs"));
    assert!(main.contains(&["merge_request::", "init(&data_dir, &cfg.merge_requests)"].concat()));
    let schema = production(include_str!("../config/schema.rs"));
    assert!(schema.contains(&["pub merge_requests: crate::bot::merge_request::", "Settings"].concat()));
}
