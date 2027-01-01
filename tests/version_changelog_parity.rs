
use std::path::Path;

/// `(major, minor, patch)`。無法解析的段落視為 0，格式壞掉的標題不會
/// 意外變成「最大」。
fn triple(v: &str) -> (u64, u64, u64) {
    let mut p = v
        .trim_start_matches('v')
        .split('.')
        .map(|x| x.parse::<u64>().unwrap_or(0));
    (
        p.next().unwrap_or(0),
        p.next().unwrap_or(0),
        p.next().unwrap_or(0),
    )
}

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

/// CHANGELOG.md 裡每個 `## vX.Y.Z` 標題的版號。
fn changelog_versions() -> Vec<String> {
    std::fs::read_to_string(root().join("CHANGELOG.md"))
        .unwrap_or_default()
        .lines()
        .filter(|l| l.starts_with("## v"))
        .filter_map(|l| l.split_whitespace().nth(1))
        .map(|v| v.trim_start_matches('v').to_string())
        .collect()
}

/// changelog.d 裡每個碎片：(檔名, 檔名版號)。README 之類不是碎片的跳過。
fn fragments() -> Vec<(String, String)> {
    let Ok(rd) = std::fs::read_dir(root().join("changelog.d")) else {
        return Vec::new();
    };
    let mut out: Vec<(String, String)> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter_map(|name| {
            kage::startup_notify::fragment_version(&name)
                .map(|(a, b, c)| (name.clone(), format!("{a}.{b}.{c}")))
        })
        .collect();
    out.sort();
    out
}

#[test]
fn kage_version_is_the_highest_entry() {
    let mut all = changelog_versions();
    all.extend(fragments().into_iter().map(|(_, v)| v));
    let highest = all
        .iter()
        .max_by_key(|v| triple(v))
        .expect("CHANGELOG.md 或 changelog.d 至少要有一個版號");
    assert_eq!(
        highest.as_str(),
        kage::VERSION,
        "最大條目 vs 執行檔版本（KAGE_VERSION）不一致——最新那條永遠不會出現在重啟通知裡"
    );
}

/// 檔名不是 `v<數字>.<數字>.<數字>-<小寫slug>.md` 的檔案（README.md 除外）
/// 不會被 build.rs、重啟通知或閘門任何一方讀到——寫了等於沒寫。
#[test]
fn every_file_in_changelog_d_is_a_well_formed_fragment() {
    let Ok(rd) = std::fs::read_dir(root().join("changelog.d")) else {
        return;
    };
    for e in rd.filter_map(|e| e.ok()) {
        let name = e.file_name().to_string_lossy().into_owned();
        if name == "README.md" {
            continue;
        }
        let ver = kage::startup_notify::fragment_version(&name)
            .unwrap_or_else(|| panic!("changelog.d/{name} 檔名格式不對，沒有任何地方會讀它"));
        let text = std::fs::read_to_string(e.path()).unwrap();
        let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
        let want = format!("## v{}.{}.{} ", ver.0, ver.1, ver.2);
        assert!(
            first.starts_with(&want) || first == want.trim_end(),
            "changelog.d/{name} 第一行要是「{}…」，實際是「{first}」",
            want.trim_end()
        );
    }
}

/// 同一個版號出現兩次 ⇒ 重啟通知會把那一版印兩次，而最大值那條看不出來。
#[test]
fn no_version_is_claimed_twice() {
    let mut seen: Vec<(String, String)> = Vec::new();
    let sources = changelog_versions()
        .into_iter()
        .map(|v| (v, "CHANGELOG.md".to_string()))
        .chain(fragments().into_iter().map(|(n, v)| (v, format!("changelog.d/{n}"))));
    for (v, from) in sources {
        if let Some((_, prev)) = seen.iter().find(|(sv, _)| *sv == v) {
            panic!("v{v} 被兩段條目認領：{prev} 與 {from}——把其中一段改成下一個號（scripts/next_version.sh）");
        }
        seen.push((v, from));
    }
}

/// 版號只有一個來源。src/ 裡任何地方再用 Cargo 的套件版號，就會在
/// Cargo.toml 凍結之後顯示舊號（needle 運行時拼，註解行不算）。
#[test]
fn src_takes_the_version_from_kage_version_only() {
    let needle = format!("{}_{}_{}", "CARGO", "PKG", "VERSION");
    let mut stack = vec![root().join("src")];
    let mut offenders = Vec::new();
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()) {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "rs") {
                let text = std::fs::read_to_string(&p).unwrap();
                for (i, l) in text.lines().enumerate() {
                    if !l.trim_start().starts_with("//") && l.contains(&needle) {
                        offenders.push(format!("{}:{}", p.display(), i + 1));
                    }
                }
            }
        }
    }
    assert!(offenders.is_empty(), "還在用 Cargo 套件版號：{offenders:?}");
    let lib = std::fs::read_to_string(root().join("src/lib.rs")).unwrap();
    let want = format!("env!(\"{}\")", "KAGE_VERSION");
    assert!(lib.contains(&want), "lib.rs 的 VERSION 要取自 KAGE_VERSION");
}
