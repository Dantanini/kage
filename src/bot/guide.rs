//! Renders the usage guide an agent reads when someone asks how to use kage.
//!
//! Pure: the same context always gives the same text. The "Telegram 指令"
//! section is generated from the command table in `commands.rs`, so a new
//! command shows up here without anyone editing prose.

use crate::bot::commands::{Audience, CommandId, Place};

/// One agent of this instance.
pub struct GuideAgent<'a> {
    pub name: &'a str,
}

/// What the guide needs to know about the running instance.
pub struct GuideContext<'a> {
    pub version: &'a str,
    pub agents: &'a [GuideAgent<'a>],
    pub main_agent: &'a str,
}

const HOW_TO_USE: &str = "\
## 怎麼用這份

- 回答時挑對方問到的那一段，用白話講，附一個可以直接照打的例子。不要整份貼出去。
- 這裡沒寫到的功能，就是你不確定。直接說不確定，請對方問主人。不要猜指令。
- 你每一輪收到的規則裡已經有的能力（排提醒、行事曆、傳檔案、問別的 agent、記每個人的回答偏好、分段訊息），細節以那邊為準。這份只講「使用者那一側」看得到、按得到、打得出來的東西。
";

const HOW_TO_TALK: &str = "\
## 怎麼跟 kage 說話

- 在某個 agent 的話題裡發訊息：直接交給那個 agent。
- 在 General（總話題）發訊息：kage 先判斷該交給誰，判斷不出來就交給預設的 agent。
- 訊息裡 @ 機器人或提到 agent 名字：會處理。只 @ 其他人、沒提到機器人：kage 不回。
- 沒登記的帳號發訊息：kage 不回應。要加人，由主人處理。
- 很快連著傳的幾則會合成一次處理。想慢慢湊齊再一次送出，用 `/multimsg`。
";

const WHAT_TO_SEND: &str = "\
## 怎麼打給 kage

- 主人先開通通話。手機開 Tailscale，用獲准的帳號打開主機的 HTTPS 網址，按「打給 kage」並允許麥克風。
- 可以說「後天早上十點提醒我繳電話費」。總機交辦後，請看主話題的收件訊息和處理結果。收到交辦不代表提醒已排好。
- 語音會送到 Google。掛斷後主話題會收到通話摘要和逐字稿，群組成員都看得到。

## 可以傳什麼

- 文字、照片（可一次多張）、檔案：都會交給 agent 看。
- 語音：有開語音功能時會先轉成文字，回覆也會附一段語音。沒開或轉失敗時，會請對方改用打字。
- 影片、動圖（20 MB 以內）：主機有裝 ffmpeg 時，會平均取樣最多 16 格畫面拼成一到兩張圖交給 agent 看，並附上長度、解析度和每格的時間；有聲音而且有開語音功能時，前 5 分鐘的聲音會轉成文字。agent 看到的是取樣畫面，不是完整影片；原檔也會一併交給它。這些在輪到這則訊息時才做：長一點的影片會讓這一則多等一會兒（訊息上會先有收到的表情），其他訊息不受影響；處理中按「⏹ 中斷本輪」會停下來。沒裝 ffmpeg 或處理失敗時只交原檔，並註明沒有抽畫面。格數、轉文字長度和開關在設定檔的 `video:`。
- 超過 20 MB 的檔案：Telegram 不讓機器人下載，kage 會當場回覆說明，請裁短或壓縮後重傳。
";

const NO_COMMAND_NEEDED: &str = "\
## 不用指令，直接講就可以的事

- 提醒：「明天早上九點提醒我回診」。agent 排的是一次性的提醒。
- 會重複的事：「每週一早上提醒我倒垃圾」。agent 會提議，下面跳一張卡，按「✅ 設定」才會建立。
- 排程要用哪個模型：沒說就跟對話同一個模型。可以說「這個輕一點」「這個重一點」：輕是較快較省的模型，中是跟對話同一個模型，重是跟對話同一個模型、想得最久。也可以說「跟對話一樣的模型」，之後用 `/model` 換了會跟著換。會重複的事還可以點名固定用某個模型。輕／中／重各用哪個模型，主人可以在設定檔的 `schedule_tiers:` 改。
- 行事曆（有接行事曆的才有）：「下週三下午三點要開會，幫我加到行事曆」。會跳確認鈕，按了才寫進去。
- 要檔案或報告：「整理成一份給我」。會以附件傳回。
- 問別的領域的事：直接問，agent 會去問負責的 agent。
- 調整回答方式：「講短一點」「不要用術語」。會記住，之後每個 agent 都照做。
";

const BUTTONS: &str = "\
## 會看到的按鈕

- 提醒下面：✅ 做完了／⏰ 晚點再說／🚫 不做了。按「晚點再說」兩小時後再提醒一次；都沒按，隔天早上會再問一次。
- agent 追問時：兩到四個選項，按一個就算回答。
- 步驟卡（agent 把要動手做的幾步排好，一次給一步）：✅ 做好了／🙋 有問題／⏹ 先停，有的還有「跳過」。按「做好了」kage 直接貼下一步，不經過 agent；按「有問題」才把那一步交給 agent 回答，問完可以繼續按。這個話題開放的成員都能按。
- 定期任務的提議卡：✅ 設定／❌ 不要。按 ✅ 才真的建立；只有提出的人或主人能按，12 小時沒按就作廢。
- 行事曆的新增、修改、刪除：✅／❌。按 ✅ 才真的寫進行事曆。
- 權限詢問卡（agent 要做沒做過的動作時）：✓ 同意一次／♾ 以後都同意／✗ 拒絕一次／🚫 永久拒絕。♾ 和 🚫 會被記住，按之前先看卡片上寫的是哪一類動作。
- 一輪跑滿 3 小時還沒完：還有動靜就自動多等十分鐘，也可以自己按「繼續 10 分鐘」；沒動靜會先問，一分鐘沒人按就停。停在權限卡等人按的時候不會到期。「⏹ 中斷本輪」隨時能按。排程喚醒的那一輪預設 1 小時，agent 排的時候可以自己設（10 分鐘到 12 小時）。
- 問題問錯話題時：「→ 轉到某某」，按了就轉給對的 agent。
";

const CAPABILITIES: &str = "\
## 你有哪些能力，和做不到的事

- 每個 agent 的工具都一樣：搜尋、直接打開網頁、執行指令（需要時可以寫小程式整理資料）。沒有哪個 agent 比較會查。
- 沒試過就不要說做不到。先試；試了不行，再說清楚是哪一步不行、是誰擋的（網站回 403、內容要在瀏覽器裡才載得出來、安全機制拒絕這個動作）。
- 別的 agent 做過類似的事，就用 KAGE_ASK 問它當時怎麼做的，不用從頭來。
- 被安全機制拒絕的動作，不要換個寫法硬試。照實說被拒絕，改走搜尋、公開資料，或請對方貼連結、截圖。
- 要做平常不能做的動作，多半由模型自己的自動審核決定，不跳權限卡。被擋下而對方真的要做：請對方在對話裡明講同意做哪一件，再做一次；風險極高的還是會擋。
- agent 不能替使用者打指令。指令要使用者自己在 Telegram 打。
- agent 自己只能排一次性的提醒。會重複的事，agent 可以照上面「可以代使用者提出的指令」那一段提議，由使用者按確認；使用者也可以自己打 `/job`。
- 不要執行 kage 執行檔、也不要翻它的內容來查功能。查這份；這份沒有的，問主人。
";

fn place_note(place: Place) -> &'static str {
    match place {
        Place::Anywhere => "",
        Place::AgentTopic => "（要在某個 agent 的話題裡打）",
        Place::ReplyToMessage => "（要回覆某則訊息後打）",
        Place::NewTopic => "（要在新開的話題裡打）",
    }
}

fn command_line(id: CommandId) -> String {
    let spec = id.spec();
    let usage = if spec.args.is_empty() {
        spec.keyword.to_string()
    } else {
        format!("{} {}", spec.keyword, spec.args)
    };
    format!("- `{usage}`：{}{}", spec.summary, place_note(spec.place))
}

fn commands_section() -> String {
    let mut out = String::from("## Telegram 指令\n\n成員都能用：\n\n");
    for id in CommandId::ALL {
        if matches!(id.spec().audience, Audience::AnyMember | Audience::AgentRoles) {
            out.push_str(&command_line(id));
            out.push('\n');
        }
    }
    out.push_str("\n只有主人能用：\n\n");
    for id in CommandId::ALL {
        if id.spec().audience == Audience::Owner {
            out.push_str(&command_line(id));
            out.push('\n');
        }
    }
    out.push_str("\n成員打了主人專用的指令，多半不會有任何反應。沒有列在這裡的指令，就是沒有。\n");
    out
}

/// The how-to for commands an agent may propose, built from the table's
/// `agent_may_propose` column. Empty when no command has it.
fn proposal_section_for(ids: impl IntoIterator<Item = CommandId>) -> String {
    let proposable: Vec<CommandId> = ids.into_iter().filter(|id| id.spec().agent_may_propose).collect();
    if proposable.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "## 可以代使用者提出的指令\n\nagent 不能替使用者打指令，但下面這些可以「提出」，由使用者按確認才會做：\n\n",
    );
    for id in &proposable {
        out.push_str(&format!(
            "- 對應 `{}`：使用者要求會重複的事（每天、每週幾、每月幾號、每隔多久）時，在回覆裡單獨一行寫 `[{}: 白話內容]`，內容照使用者的話寫，不用自己改成指令格式。\n",
            id.keyword(),
            crate::bot::job_proposal::MARKER
        ));
    }
    out.push_str(
        "\n提出之後：\n\n\
         - kage 會把那一行拿掉，在回覆下面貼一張卡片，附「✅ 設定」「❌ 不要」。\n\
         - 你要跟對方說「按確認才會設定」，不能說已經設好。\n\
         - 只有有人當場在問的回合才能提；排程喚醒、轉手、追問的回合提了也不會有卡片。\n\
         - 一則回覆最多提一個；每個 agent 同時最多三個等著確認。\n\
         - 只有提出的人或主人能按；12 小時沒按就作廢，按「不要」也一樣作廢。\n",
    );
    out
}

fn instance_section(ctx: &GuideContext) -> String {
    let mut out = String::from("## 這個實例\n\n");
    out.push_str(&format!("- 主 agent：{}\n", ctx.main_agent));
    out.push_str("- 這個實例的 agent：\n");
    for a in ctx.agents {
        let mark = if a.name == ctx.main_agent { "（主 agent）" } else { "" };
        out.push_str(&format!("  - {}{}\n", a.name, mark));
    }
    out
}

/// Render the whole guide. Pure and deterministic.
pub fn render(ctx: &GuideContext) -> String {
    let parts: Vec<String> = [
        format!(
            "# kage 使用導覽（給 agent 讀，用來回答「怎麼用」）\n\n這份導覽由程式產生，對應 kage 版本 {}。版本更新後會重新產生；若和實際行為有出入，以實際行為為準，並告訴主人。\n",
            ctx.version
        ),
        HOW_TO_USE.to_string(),
        HOW_TO_TALK.to_string(),
        WHAT_TO_SEND.to_string(),
        NO_COMMAND_NEEDED.to_string(),
        commands_section(),
        proposal_section_for(CommandId::ALL),
        BUTTONS.to_string(),
        crate::bot::step_cards::guide_section(),
        CAPABILITIES.to_string(),
        instance_section(ctx),
    ]
    .into_iter()
    .filter(|p| !p.is_empty())
    .collect();
    parts.join("\n")
}

/// Name of the built-in skill the guide is published as.
pub const SKILL_NAME: &str = "kage-guide";

/// The agent that handles unrouted messages: the supervisor when set and
/// non-empty, else the fallback. Same rule the router uses for "the main
/// agent"; kept local here until a shared helper exists.
pub fn main_agent_name<'a>(supervisor: Option<&'a str>, fallback: &'a str) -> &'a str {
    match supervisor {
        Some(s) if !s.is_empty() => s,
        _ => fallback,
    }
}

/// The SKILL.md text: frontmatter plus the rendered guide.
pub fn skill_file_contents(ctx: &GuideContext) -> String {
    format!(
        "---\nname: {SKILL_NAME}\ndescription: 有人問 kage 能做什麼、怎麼用、有哪些指令或按鈕，或你不確定某個功能時，先讀這份（由 kage 依目前版本產生）\n---\n\n{}",
        render(ctx)
    )
}

/// Write the guide as a built-in skill under `data_dir`, replacing any earlier
/// copy. The file is written beside its target and renamed into place so a
/// reader never sees a half-written file.
pub fn write_builtin_skill(
    data_dir: &std::path::Path,
    ctx: &GuideContext,
) -> std::io::Result<std::path::PathBuf> {
    let dir = data_dir.join(crate::skills::BUILTIN_DIR).join(SKILL_NAME);
    std::fs::create_dir_all(&dir)?;
    let target = dir.join("SKILL.md");
    let tmp = dir.join("SKILL.md.tmp");
    std::fs::write(&tmp, skill_file_contents(ctx))?;
    std::fs::rename(&tmp, &target)?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> String {
        let agents = [GuideAgent { name: "alpha" }, GuideAgent { name: "beta" }];
        render(&GuideContext { version: "9.8.7", agents: &agents, main_agent: "alpha" })
    }

    fn command_lines(out: &str) -> Vec<&str> {
        out.lines().filter(|l| l.starts_with("- `/")).collect()
    }

    #[test]
    fn joblist_line_tells_agents_what_close_does_and_who_can_press_it() {
        let out = sample();
        let line = command_lines(&out)
            .into_iter()
            .find(|l| l.starts_with("- `/joblist`"))
            .expect("/joblist line");
        for needle in ["「✖ 關閉」", "只收掉那則訊息", "不動任何排程", "關閉的按鈕都只有主人能按"] {
            assert!(line.contains(needle), "{needle} missing: {line}");
        }
    }

    #[test]
    fn every_keyword_is_on_exactly_one_command_line() {
        let out = sample();
        let lines = command_lines(&out);
        for id in CommandId::ALL {
            let needle = format!("- `{}", id.keyword());
            let hits = lines
                .iter()
                .filter(|l| {
                    l.strip_prefix(needle.as_str())
                        .is_some_and(|rest| rest.starts_with(' ') || rest.starts_with('`'))
                })
                .count();
            assert_eq!(hits, 1, "{} should be on exactly one line", id.keyword());
        }
    }

    #[test]
    fn owner_commands_sit_under_the_owner_heading_and_members_do_not() {
        let out = sample();
        let split = out.find("只有主人能用").expect("owner heading");
        let (member_part, owner_part) = out.split_at(split);
        let commands_start = member_part.find("## Telegram 指令").expect("commands heading");
        let member_part = &member_part[commands_start..];
        let owner_part = &owner_part[..owner_part.find("## 會看到的按鈕").unwrap()];
        for id in CommandId::ALL {
            let needle = format!("- `{}", id.keyword());
            let in_owner = owner_part.lines().any(|l| l.starts_with(&needle));
            let in_member = member_part.lines().any(|l| l.starts_with(&needle));
            if id.spec().audience == Audience::Owner {
                assert!(in_owner && !in_member, "{}", id.keyword());
            } else {
                assert!(in_member && !in_owner, "{}", id.keyword());
            }
        }
    }

    #[test]
    fn version_and_agents_appear_and_main_is_marked() {
        let out = sample();
        assert!(out.contains("9.8.7"));
        assert!(out.contains("主 agent：alpha"));
        assert!(out.contains("alpha（主 agent）"));
        assert!(out.contains("beta"));
        assert!(!out.contains("beta（主 agent）"));
    }

    #[test]
    fn sections_come_in_order() {
        let out = sample();
        let heads = [
            "由程式產生",
            "## 怎麼用這份",
            "## 怎麼跟 kage 說話",
            "## 怎麼打給 kage",
            "## 可以傳什麼",
            "## 不用指令，直接講就可以的事",
            "## Telegram 指令",
            "## 會看到的按鈕",
            "## agent 可以準備的檔",
            "## 你有哪些能力，和做不到的事",
            "## 這個實例",
        ];
        let mut last = 0;
        for h in heads {
            let at = out.find(h).unwrap_or_else(|| panic!("missing {h}"));
            assert!(at >= last, "{h} out of order");
            last = at;
        }
    }

    #[test]
    fn place_notes_are_generated_from_the_table() {
        let out = sample();
        let trace = out.lines().find(|l| l.starts_with("- `/trace")).unwrap();
        assert!(trace.contains("要回覆某則訊息後打"));
        let restart = out.lines().find(|l| l.starts_with("- `/restart")).unwrap();
        assert!(!restart.contains("（要"));
    }

    #[test]
    fn the_proposal_section_comes_from_the_table_and_teaches_the_marker_and_the_confirm() {
        let out = sample();
        let start = out.find("## 可以代使用者提出的指令").expect("section present");
        let section = &out[start..start + out[start..].find("## 會看到的按鈕").unwrap()];
        let job = CommandId::Job.keyword();
        assert!(section.lines().any(|l| l.starts_with("- 對應") && l.contains(&format!("`{job}`"))), "the /job line is in it");
        assert!(section.contains(&format!("[{}:", crate::bot::job_proposal::MARKER)));
        assert!(section.contains("按確認才會設定"));
        assert!(section.contains("當場在問"));
        for id in CommandId::ALL {
            if !id.spec().agent_may_propose {
                assert!(!section.contains(&format!("`{}`", id.keyword())), "{}", id.keyword());
            }
        }
        assert!(start > out.find("## Telegram 指令").unwrap());
    }

    /// A button or a file format an agent is never told about is one it
    /// cannot use: the step card's buttons are in the button list, and the
    /// formats of both files an agent may prepare are in the guide itself.
    #[test]
    fn the_guide_lists_the_step_card_buttons_and_both_file_formats() {
        let out = sample();
        let buttons = &out[out.find("## 會看到的按鈕").unwrap()..out.find("## agent 可以準備的檔").expect("the formats section follows the buttons")];
        let line = buttons.lines().find(|l| l.starts_with("- 步驟卡")).expect("a step card line among the buttons");
        assert!(line.contains("做好了") && line.contains("有問題") && line.contains("先停"), "{line}");
        let formats = &out[out.find("## agent 可以準備的檔").unwrap()..out.find("## 你有哪些能力").unwrap()];
        assert!(formats.contains(&format!("[{}: file=", crate::bot::step_cards::MARKER)), "the marker");
        assert!(formats.contains("steps:") && formats.contains("finish_prompt:"), "the steps file");
        assert!(formats.contains(crate::bot::menu::MENU_FILE) && formats.contains("items:") && formats.contains("action: prompt"), "the menu file");
    }

    #[test]
    fn with_no_proposable_command_the_section_is_absent() {
        assert_eq!(proposal_section_for([CommandId::Joblist, CommandId::Effort]), "");
        assert!(proposal_section_for([CommandId::Job]).contains("/job"));
    }

    /// The guide says how long a turn runs before kage asks; the number is the
    /// one the code uses.
    #[test]
    fn the_guide_states_the_real_turn_limit() {
        let hours = crate::bot::turn_control::TURN_LIMIT.as_secs() / 3600;
        let out = sample();
        assert!(out.contains(&format!("一輪跑滿 {hours} 小時")), "{out}");
    }

    /// And the one a scheduled turn gets, in the same item.
    #[test]
    fn the_guide_states_the_real_limit_of_a_scheduled_turn() {
        use crate::bot::job_limit::{in_words, DEFAULT, MAX, MIN};
        let out = sample();
        let item = out.lines().find(|l| l.starts_with("- 一輪跑滿")).expect("the item about a turn's time");
        let told = format!("排程喚醒的那一輪預設 {}，agent 排的時候可以自己設（{}到 {}）", in_words(DEFAULT), in_words(MIN), in_words(MAX));
        assert!(item.contains(&told), "{item}\nmissing: {told}");
    }

    /// Choosing the model of a scheduled job, in the words people use, with
    /// the section of the config that changes a tier.
    #[test]
    fn the_guide_says_how_to_choose_a_scheduled_jobs_model() {
        use crate::bot::job_tier::{JobTier, TierSettings};
        use crate::bot::vendor::{TierModel, Vendor};
        let out = sample();
        let item = out.lines().find(|l| l.starts_with("- 排程要用哪個模型")).expect("the item about a job's model");
        for tier in JobTier::ALL {
            let from = item.find(&format!("{}是", tier.label())).unwrap_or_else(|| panic!("{tier:?}: {item}"));
            let told = item[from..].split(['，', '。']).next().unwrap();
            for kind in crate::config::DispatcherKind::ALL {
                let keeps = Vendor::tier_plan(*kind, *tier, &TierSettings::default()).model == TierModel::Keep;
                assert_eq!(told.contains("跟對話同一個模型"), keeps, "{kind:?}: {told}");
            }
        }
        for needle in ["「跟對話一樣的模型」", "固定用某個模型", "`/model`", "`schedule_tiers:`"] {
            assert!(item.contains(needle), "missing {needle}: {item}");
        }
        let talk = out.find("## 不用指令，直接講就可以的事").unwrap();
        let commands = out.find("## Telegram 指令").unwrap();
        assert!((talk..commands).contains(&out.find(item).unwrap()));
    }

    #[test]
    fn rendering_is_deterministic() {
        assert_eq!(sample(), sample());
    }

    fn ctx_v<'a>(v: &'a str, agents: &'a [GuideAgent<'a>]) -> GuideContext<'a> {
        GuideContext { version: v, agents, main_agent: "alpha" }
    }

    #[test]
    fn the_written_file_is_the_frontmatter_plus_the_rendered_guide() {
        let data = tempfile::tempdir().unwrap();
        let agents = [GuideAgent { name: "alpha" }];
        let ctx = ctx_v("1.0.0", &agents);
        let path = write_builtin_skill(data.path(), &ctx).unwrap();
        assert_eq!(path, data.path().join("builtin-skills/kage-guide/SKILL.md"));
        let got = std::fs::read_to_string(&path).unwrap();
        assert_eq!(got, skill_file_contents(&ctx));
        assert!(got.starts_with("---\nname: kage-guide\ndescription: "));
        assert!(got.ends_with(&render(&ctx)));
    }

    #[test]
    fn the_written_file_loads_as_a_builtin_skill() {
        let data = tempfile::tempdir().unwrap();
        let agents = [GuideAgent { name: "alpha" }];
        write_builtin_skill(data.path(), &ctx_v("1.0.0", &agents)).unwrap();
        let reg = crate::skills::SkillsRegistry::load_all(data.path(), &[]);
        let s = reg.get("kage-guide").expect("loaded");
        assert!(s.builtin);
        assert!(!s.description.is_empty());
    }

    #[test]
    fn writing_again_overwrites_and_leaves_no_temp_file() {
        let data = tempfile::tempdir().unwrap();
        let agents = [GuideAgent { name: "alpha" }];
        write_builtin_skill(data.path(), &ctx_v("1.0.0", &agents)).unwrap();
        let path = write_builtin_skill(data.path(), &ctx_v("2.0.0", &agents)).unwrap();
        let got = std::fs::read_to_string(&path).unwrap();
        assert!(got.contains("2.0.0") && !got.contains("1.0.0"));
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("SKILL.md")]);
    }

    #[test]
    fn a_failed_write_is_an_error_not_a_panic() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join("builtin-skills"), "a file").unwrap();
        let agents = [GuideAgent { name: "alpha" }];
        assert!(write_builtin_skill(data.path(), &ctx_v("1.0.0", &agents)).is_err());
    }

    #[test]
    fn main_agent_is_the_supervisor_else_the_fallback() {
        assert_eq!(main_agent_name(Some("a"), "b"), "a");
        assert_eq!(main_agent_name(None, "b"), "b");
        assert_eq!(main_agent_name(Some(""), "b"), "b");
    }
}
