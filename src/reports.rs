
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// 範本落地後的絕對路徑，開機時設定一次。
///
/// 用行程層級的 OnceLock 而不是把 data dir 一路傳進 grounding builder：範本位置
/// 在整個行程生命週期裡是單一固定值，而要傳的話得穿過兩個 dispatcher 和它們所有
/// 的測試。重點是**明確初始化**（開機時 `install_template` 設定），不是去讀環境
/// 變數——今天早上剛因為「靠繼承來的環境」讓六個 agent 全掛，同樣的錯不再犯。
static TEMPLATE_PATH: OnceLock<PathBuf> = OnceLock::new();

/// 給 agent 的範本路徑。開機時已安裝就是絕對路徑；還沒安裝（測試、或 data dir
/// 唯讀）則退回相對路徑，agent 仍看得懂該去哪找。
pub fn template_path() -> String {
    TEMPLATE_PATH
        .get()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| format!("<kage-data>/{TEMPLATE_REL_PATH}"))
}

/// 範本本體。編進執行檔，所以任何一台機器、任何部署方式都拿得到同一份。
pub const REPORT_TEMPLATE: &str = include_str!("../assets/report-template.html");

/// 範本落地後的相對路徑（相對於 data dir）。
pub const TEMPLATE_REL_PATH: &str = "reports/_template.html";

/// 把範本寫進 `<data_dir>/reports/_template.html`，回傳絕對路徑。
///
/// 每次啟動都覆寫，這是刻意的：範本歸 kage 版本管，不是使用者的檔案。有人手改
/// 了它，下次重啟就會被 kage 版本蓋回去——否則各機器會慢慢漂移，而「所有 agent
/// 產出一致」正是這件事的重點。
pub fn install_template(data_dir: &Path) -> std::io::Result<PathBuf> {
    let path = data_dir.join(TEMPLATE_REL_PATH);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, REPORT_TEMPLATE)?;
    // 只有第一次會成功；重複安裝（測試裡會發生）不覆蓋，回傳值仍是本次的路徑。
    let _ = TEMPLATE_PATH.set(path.clone());
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_daemon_path_actually_installs_the_template() {
        // v0.0.49 出貨時這個呼叫被放進 `run_eval`（`kage eval` 子指令）而不是
        // daemon 的 `run()`，所以它從來沒有執行過：範本沒落地，連「安裝失敗」
        // 的 warn 都沒有——而 grounding 卻叫每個 agent 去讀那個不存在的檔案。
        //
        // 型別檢查抓不到這種錯（兩個函式都合法），既有的測試也抓不到（它們測
        // 範本內容，不測「有沒有被接進開機流程」）。所以改成讀原始碼斷言。
        let main_rs = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/main.rs"),
        )
        .expect("讀不到 src/main.rs");

        let run_start = main_rs
            .find("async fn run()")
            .expect("找不到 daemon 進入點 `async fn run()`");
        // 下一個頂層 `fn`/`async fn` 就是 run() 的結尾。
        let rest = &main_rs[run_start + 1..];
        let run_end = rest
            .find("\nasync fn ")
            .or_else(|| rest.find("\nfn "))
            .map(|i| run_start + 1 + i)
            .unwrap_or(main_rs.len());
        let run_body = &main_rs[run_start..run_end];

        assert!(
            run_body.contains("install_template"),
            "daemon 的 run() 沒有呼叫 install_template——範本不會落地，而 grounding \
             會叫每個 agent 去讀一個不存在的檔案，且沒有任何錯誤訊息"
        );
    }

    #[test]
    fn install_writes_the_template_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let p = install_template(dir.path()).unwrap();
        assert!(p.exists());
        let first = std::fs::read_to_string(&p).unwrap();
        assert_eq!(first, REPORT_TEMPLATE);

        // 使用者手改後重啟 → 蓋回 kage 版本，避免各機器慢慢漂移。
        std::fs::write(&p, "被改壞了").unwrap();
        install_template(dir.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), REPORT_TEMPLATE);
    }

    #[test]
    fn template_is_self_contained() {
        // 理由不是「讀者的裝置沒有網路」——通常有。是三點：報告以 `content://` 這種本機
        // 檔案來源開啟，外部載入不保證被允許且**失敗時不報錯**，只會版面壞掉；
        // 報告是紀錄，要能在一年後還畫得出圖，而 CDN 網址會消失；內嵌的東西開檔
        // 就有，不用等。
        let t = REPORT_TEMPLATE;
        for needle in ["http://", "https://cdn", "//cdn.", "fonts.googleapis", "unpkg.com", "jsdelivr"] {
            assert!(
                !t.contains(needle),
                "範本含有外部資源 {needle:?}，離線開啟會失效"
            );
        }
        assert!(!t.contains("<link rel=\"stylesheet\""), "不可以有外部樣式表");
        assert!(!t.contains("<script src="), "不可以載外部 JS");
    }

    #[test]
    fn template_carries_the_four_layer_structure() {
        let t = REPORT_TEMPLATE;
        assert!(t.contains("class=\"hero\""), "① 結論列：進來第一眼就知道結果");
        assert!(t.contains("class=\"stats\""), "② 關鍵數字：掃一眼，不要塞進句子");
        assert!(t.contains("class=\"todo\""), "③ 要做什麼：跟「發生什麼事」分開");
        assert!(t.contains("<details>"), "④ 推導證據：收合，想看的人自己點");
    }

    #[test]
    fn template_supports_charts_tabs_and_both_themes() {
        let t = REPORT_TEMPLATE;
        // 「像個真的網頁一樣」= 圖表 + 分頁。圖表必須是內嵌 SVG——離線環境下
        // 沒有任何圖表函式庫可用。
        assert!(t.contains("<svg"), "要有內嵌 SVG 圖表範例");
        assert!(t.contains("class=\"tabs\""), "要有分頁範例");
        // 深色模式很常見；系統偏好和頁面自己的切換都要處理。
        assert!(t.contains("prefers-color-scheme:dark"), "要跟隨系統深色模式");
        assert!(t.contains("[data-theme=dark]"), "檢視者的主題切換要能覆蓋系統偏好");
        // body 橫向捲動是手機上最刺眼的破圖。寬內容要自己包捲動容器。
        assert!(t.contains("overflow-x:hidden"), "body 不可橫向捲動");
        assert!(t.contains(".scroll{overflow-x:auto"), "寬內容要有自己的捲動容器");
        assert!(t.contains("viewport"), "要有 viewport meta，否則手機會用桌面寬度渲染");
    }

    /// `#rgb` 或 `#rrggbb` 的 WCAG 相對亮度。
    fn relative_luminance(hex: &str) -> f64 {
        let h = hex.trim_start_matches('#');
        let full: String = if h.len() == 3 {
            h.chars().flat_map(|c| [c, c]).collect()
        } else {
            h.to_string()
        };
        assert_eq!(full.len(), 6, "不是 #rgb 或 #rrggbb 色碼：{hex:?}");
        let channel = |i: usize| {
            let v = u8::from_str_radix(&full[i..i + 2], 16)
                .unwrap_or_else(|_| panic!("不是十六進位色碼：{hex:?}"));
            let c = f64::from(v) / 255.0;
            if c <= 0.03928 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(0) + 0.7152 * channel(2) + 0.0722 * channel(4)
    }

    /// 兩個色碼的 WCAG 對比（1.0 到 21.0）。
    fn contrast_ratio(a: &str, b: &str) -> f64 {
        let (la, lb) = (relative_luminance(a), relative_luminance(b));
        let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
        (hi + 0.05) / (lo + 0.05)
    }

    /// 範本裡每一個定義色票的區塊（`{` 到 `}` 之間的內容）。
    fn palette_blocks(t: &str) -> Vec<&str> {
        let marker = "--ink3:";
        let mut blocks = Vec::new();
        let mut from = 0;
        while let Some(i) = t[from..].find(marker) {
            let at = from + i;
            let start = t[..at].rfind('{').expect("色票定義前面找不到 {") + 1;
            let end = at + t[at..].find('}').expect("色票定義後面找不到 }");
            blocks.push(&t[start..end]);
            from = end;
        }
        blocks
    }

    /// 從一個色票區塊取出某個變數的值。
    fn css_var<'a>(block: &'a str, name: &str) -> &'a str {
        let key = format!("{name}:");
        let at = block
            .find(&key)
            .unwrap_or_else(|| panic!("色票區塊少了 {name}：{block}"));
        block[at + key.len()..]
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
    }

    #[test]
    fn faintest_text_colour_is_readable_on_every_surface_in_every_palette() {
        // --ink3 是最淡的一級說明文字：結論列的類型標示、數字卡的標籤、收合區的
        // 「展開」、表頭、圖表軸標、頁尾，全部是小字。
        //
        // 門檻選 4.5:1（WCAG AA 對一般大小文字的要求），沒選大字用的 3:1：
        // 這些字都在 0.8rem 上下，而報告是在手機上讀的，3:1 的小字讀起來吃力。
        const MIN_RATIO: f64 = 4.5;

        // 三種底色都要過，不只頁面底色：標籤和「展開」疊在卡片（--card）上；
        // 表頭是元素選擇器，表格放在哪就疊在哪——直接放在區塊裡是 --bg，放進
        // 待辦區塊就是 --soft。
        const SURFACES: [&str; 3] = ["--bg", "--card", "--soft"];

        let blocks = palette_blocks(REPORT_TEMPLATE);
        // 色票有四份：預設淺色、跟隨系統的深色、檢視者手動切換的深色與淺色。
        // 每一份都要檢查；只修其中一份，另一條路徑進來的人照樣讀不清楚。
        assert_eq!(
            blocks.len(),
            4,
            "色票區塊數變了（預設淺色、系統深色、手動深色、手動淺色）；\
             新增或移除主題時要一起確認每一份的文字對比"
        );

        for block in blocks {
            let ink3 = css_var(block, "--ink3");
            for surface in SURFACES {
                let colour = css_var(block, surface);
                let ratio = contrast_ratio(ink3, colour);
                assert!(
                    ratio >= MIN_RATIO,
                    "--ink3 {ink3} 疊在 {surface} {colour} 上對比只有 {ratio:.2}:1，\
                     小字需要 {MIN_RATIO}:1 以上"
                );
            }

            // 層次不能反過來：--ink3 調深之後仍然要比 --ink2 淡，否則「次要」
            // 和「最淡」兩級文字就分不出來了。
            let page = css_var(block, "--bg");
            let ink2 = css_var(block, "--ink2");
            assert!(
                contrast_ratio(ink3, page) < contrast_ratio(ink2, page),
                "--ink3 {ink3} 對頁面底色的對比不該高於 --ink2 {ink2}"
            );
        }
    }
}
