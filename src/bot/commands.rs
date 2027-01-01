//! The one table of every slash command the bot recognises.
//!
//! Matching (`admin.rs`, `menu.rs`, ...), the Telegram command menus
//! (`main.rs`) and the generated usage guide (`guide.rs`) all read from here.
//! Adding a command means adding a [`CommandId`] variant and a spec; the
//! exhaustive `match` in [`CommandId::spec`] refuses to compile without one,
//! and `tests/commands_single_source.rs` refuses a command keyword written as
//! a raw string anywhere else under `src/`.

/// Who may use a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audience {
    /// Any registered member.
    AnyMember,
    /// A role the targeted agent admits.
    AgentRoles,
    /// The owner only.
    Owner,
}

/// Where a command is meant to be typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Anywhere,
    AgentTopic,
    ReplyToMessage,
    NewTopic,
}

/// Every slash command, one variant each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommandId {
    Effort,
    Model,
    Modelauth,
    Newagent,
    Allow,
    Rename,
    Restart,
    Deploy,
    Dev,
    Broadcast,
    Job,
    Joblist,
    Multimsg,
    Reviewer,
    Menu,
    Trace,
}

/// Everything known about one command.
#[derive(Debug, Clone, Copy)]
pub struct CommandSpec {
    /// The keyword with its leading slash, e.g. `/job`.
    pub keyword: &'static str,
    /// Argument placeholder shown in the guide; empty when none.
    pub args: &'static str,
    pub audience: Audience,
    pub place: Place,
    pub summary: &'static str,
    /// Whether the command answers with buttons.
    pub buttons: bool,
    /// Description in the owner-scope Telegram menu; `None` = not listed.
    pub owner_menu: Option<&'static str>,
    /// Description in the member-scope Telegram menu; `None` = not listed.
    pub member_menu: Option<&'static str>,
    /// Whether an agent may propose this command in its reply on the
    /// requester's behalf, to be confirmed by a button press. Never true for
    /// an owner-only command.
    pub agent_may_propose: bool,
}

const EFFORT: CommandSpec = CommandSpec {
    keyword: "/effort",
    args: "",
    audience: Audience::AgentRoles,
    place: Place::Anywhere,
    summary: "看或調整 agent 的思考強度（只能調自己有權限的 agent）。",
    buttons: true,
    owner_menu: Some("改 agent 預設 reasoning level (L1–L5)"),
    member_menu: Some("改 agent 預設 reasoning level (L1–L5)"),
    agent_may_propose: false,
};
const MODEL: CommandSpec = CommandSpec {
    keyword: "/model",
    args: "",
    audience: Audience::AgentRoles,
    place: Place::Anywhere,
    summary: "看或調整 agent 用的模型（只能調自己有權限的 agent）。",
    buttons: true,
    owner_menu: Some("改 agent 用的 dispatcher / model"),
    member_menu: Some("改 agent 用的 dispatcher / model"),
    agent_may_propose: false,
};
const MODELAUTH: CommandSpec = CommandSpec {
    keyword: "/modelauth",
    args: "",
    audience: Audience::AnyMember,
    place: Place::Anywhere,
    summary: "模型登入過期時重新登入：照按鈕選廠商，再把授權碼用「回覆」的方式回到登入連結那則訊息。",
    buttons: true,
    owner_menu: Some("重新登入模型供應商"),
    member_menu: Some("重新登入模型供應商"),
    agent_may_propose: false,
};
const NEWAGENT: CommandSpec = CommandSpec {
    keyword: "/newagent",
    args: "<名稱>",
    audience: Audience::Owner,
    place: Place::NewTopic,
    summary: "在新開的話題裡下這個指令，把該話題登記成一個 agent。",
    buttons: false,
    owner_menu: Some("<名字> 把目前 topic 建成 agent"),
    member_menu: None,
    agent_may_propose: false,
};
const ALLOW: CommandSpec = CommandSpec {
    keyword: "/allow",
    args: "<稱呼>",
    audience: Audience::Owner,
    place: Place::ReplyToMessage,
    summary: "在某個話題裡回覆一位成員的訊息並下這個指令，開放那位成員使用這個話題；重啟後生效。",
    buttons: false,
    owner_menu: Some("回覆成員訊息，登記此話題使用權限"),
    member_menu: None,
    agent_may_propose: false,
};
const RENAME: CommandSpec = CommandSpec {
    keyword: "/rename",
    args: "",
    audience: Audience::Owner,
    place: Place::Anywhere,
    summary: "替 agent 改名。",
    buttons: true,
    owner_menu: Some("改 forum topic 名 + agent + config"),
    member_menu: None,
    agent_may_propose: false,
};
const RESTART: CommandSpec = CommandSpec {
    keyword: "/restart",
    args: "",
    audience: Audience::Owner,
    place: Place::Anywhere,
    summary: "重啟 kage；有 agent 還在回答時會先擋下，並給一顆「仍要重啟」的按鈕。",
    buttons: true,
    owner_menu: Some("重啟 kage（watchdog 接住）"),
    member_menu: None,
    agent_may_propose: false,
};
const DEPLOY: CommandSpec = CommandSpec {
    keyword: "/deploy",
    args: "",
    audience: Audience::Owner,
    place: Place::Anywhere,
    summary: "拉最新程式、建置並重啟（要有部署服務的實例才有用）。",
    buttons: true,
    owner_menu: Some("pull develop + rebuild + 重啟"),
    member_menu: None,
    agent_may_propose: false,
};
const DEV: CommandSpec = CommandSpec {
    keyword: "/dev",
    args: "<內容>",
    audience: Audience::Owner,
    place: Place::Anywhere,
    summary: "把文字交給開發用的 agent（要先在設定開啟）。",
    buttons: false,
    owner_menu: Some("<text> 丟給 dev agent 修自己"),
    member_menu: None,
    agent_may_propose: false,
};
const BROADCAST: CommandSpec = CommandSpec {
    keyword: "/broadcast",
    args: "<內容>",
    audience: Audience::Owner,
    place: Place::Anywhere,
    summary: "把同一段文字送給每個 agent。",
    buttons: false,
    owner_menu: Some("<text> 同一句話 dispatch 給所有 agent"),
    member_menu: None,
    agent_may_propose: false,
};
const JOB: CommandSpec = CommandSpec {
    keyword: "/job",
    args: "[內容]",
    audience: Audience::AnyMember,
    place: Place::AgentTopic,
    summary: "設定會重複的定期任務（每天、每週幾、每月幾號、每隔多久），由這個話題的 agent 幫忙寫好；只打指令不加內容，agent 會反過來問要什麼。",
    buttons: false,
    owner_menu: Some("[text] 設定定期任務，路由到當前 agent"),
    member_menu: Some("[內容] 設定定期任務（例：每週整理這週的重點）"),
    agent_may_propose: true,
};
const JOBLIST: CommandSpec = CommandSpec {
    keyword: "/joblist",
    args: "",
    audience: Audience::AnyMember,
    place: Place::Anywhere,
    summary: "列出定期任務；在 agent 的話題裡只看那個 agent 的。每則清單最底下的「✖ 關閉」只收掉那則訊息，不動任何排程。取消、跳過一次、重新啟用、關閉的按鈕都只有主人能按。",
    buttons: true,
    owner_menu: Some("查看所有排程，可取消"),
    member_menu: Some("看這個主題的排程清單"),
    agent_may_propose: false,
};
const MULTIMSG: CommandSpec = CommandSpec {
    keyword: "/multimsg",
    args: "[done]",
    audience: Audience::AnyMember,
    place: Place::Anywhere,
    summary: "開始收集多則訊息和檔案，打 `/multimsg done` 或按「完成」才一次送給 agent；最多 30 則，10 分鐘沒動作會自動送出。",
    buttons: true,
    owner_menu: Some("連續傳多則訊息/檔案，一次送給 agent"),
    member_menu: Some("連續傳多則訊息/檔案，一次送給 agent"),
    agent_may_propose: false,
};
const REVIEWER: CommandSpec = CommandSpec {
    keyword: "/reviewer",
    args: "[on|off]",
    audience: Audience::Owner,
    place: Place::Anywhere,
    summary: "查看或開關回覆的語意審查。",
    buttons: true,
    owner_menu: Some("複審開關 on/off"),
    member_menu: None,
    agent_may_propose: false,
};
const MENU: CommandSpec = CommandSpec {
    keyword: "/menu",
    args: "",
    audience: Audience::AgentRoles,
    place: Place::AgentTopic,
    summary: "叫出這個 agent 的快捷選單。一般選單限本人，已設定的共用面板可由指定成員直接操作。",
    buttons: true,
    owner_menu: Some("顯示這個 topic agent 的快捷選單"),
    member_menu: Some("顯示這個 topic agent 的快捷選單"),
    agent_may_propose: false,
};
const TRACE: CommandSpec = CommandSpec {
    keyword: "/trace",
    args: "",
    audience: Audience::Owner,
    place: Place::ReplyToMessage,
    summary: "回覆某則訊息後下這個指令，查那則訊息是哪一輪產生的（agent、模型、時間）。",
    buttons: false,
    owner_menu: None,
    member_menu: None,
    agent_may_propose: false,
};

/// Order of the member-scope Telegram menu (the owner menu follows `ALL`).
const MEMBER_MENU_ORDER: [CommandId; 7] = [
    CommandId::Job,
    CommandId::Joblist,
    CommandId::Modelauth,
    CommandId::Model,
    CommandId::Effort,
    CommandId::Multimsg,
    CommandId::Menu,
];

impl CommandId {
    /// Every command; the order is the owner-scope Telegram menu order.
    pub const ALL: [CommandId; 16] = [
        CommandId::Effort,
        CommandId::Model,
        CommandId::Modelauth,
        CommandId::Newagent,
        CommandId::Allow,
        CommandId::Rename,
        CommandId::Restart,
        CommandId::Deploy,
        CommandId::Dev,
        CommandId::Broadcast,
        CommandId::Job,
        CommandId::Joblist,
        CommandId::Multimsg,
        CommandId::Reviewer,
        CommandId::Menu,
        CommandId::Trace,
    ];

    /// Exhaustive on purpose: a new variant without a spec does not compile.
    pub const fn spec(self) -> &'static CommandSpec {
        match self {
            CommandId::Effort => &EFFORT,
            CommandId::Model => &MODEL,
            CommandId::Modelauth => &MODELAUTH,
            CommandId::Newagent => &NEWAGENT,
            CommandId::Allow => &ALLOW,
            CommandId::Rename => &RENAME,
            CommandId::Restart => &RESTART,
            CommandId::Deploy => &DEPLOY,
            CommandId::Dev => &DEV,
            CommandId::Broadcast => &BROADCAST,
            CommandId::Job => &JOB,
            CommandId::Joblist => &JOBLIST,
            CommandId::Multimsg => &MULTIMSG,
            CommandId::Reviewer => &REVIEWER,
            CommandId::Menu => &MENU,
            CommandId::Trace => &TRACE,
        }
    }

    /// The keyword with its leading slash.
    pub fn keyword(self) -> &'static str {
        self.spec().keyword
    }

    /// The keyword without the slash (the name Telegram menus use).
    pub fn name(self) -> &'static str {
        self.keyword().trim_start_matches('/')
    }
}

/// `(name, description)` pairs for the owner-scope Telegram menu.
pub fn owner_menu() -> Vec<(&'static str, &'static str)> {
    CommandId::ALL
        .iter()
        .filter_map(|c| c.spec().owner_menu.map(|d| (c.name(), d)))
        .collect()
}

/// `(name, description)` pairs for the member-scope Telegram menu.
pub fn member_menu() -> Vec<(&'static str, &'static str)> {
    MEMBER_MENU_ORDER
        .iter()
        .filter_map(|c| c.spec().member_menu.map(|d| (c.name(), d)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exhaustive on purpose: a new variant forces this to be updated.
    fn index(c: CommandId) -> usize {
        match c {
            CommandId::Effort => 0,
            CommandId::Model => 1,
            CommandId::Modelauth => 2,
            CommandId::Newagent => 3,
            CommandId::Allow => 4,
            CommandId::Rename => 5,
            CommandId::Restart => 6,
            CommandId::Deploy => 7,
            CommandId::Dev => 8,
            CommandId::Broadcast => 9,
            CommandId::Job => 10,
            CommandId::Joblist => 11,
            CommandId::Multimsg => 12,
            CommandId::Reviewer => 13,
            CommandId::Menu => 14,
            CommandId::Trace => 15,
        }
    }

    #[test]
    fn all_contains_every_variant_exactly_once() {
        let mut seen = [0usize; 16];
        for c in CommandId::ALL {
            seen[index(c)] += 1;
        }
        assert_eq!(seen, [1; 16]);
    }

    #[test]
    fn keywords_are_slash_plus_lowercase_and_unique() {
        let mut names = std::collections::HashSet::new();
        for c in CommandId::ALL {
            let k = c.keyword();
            assert!(k.starts_with('/'), "{k}");
            assert!(k[1..].chars().all(|ch| ch.is_ascii_lowercase()), "{k}");
            assert_eq!(c.name(), &k[1..]);
            assert!(names.insert(k), "duplicate keyword {k}");
        }
    }

    #[test]
    fn owner_menu_is_the_original_list_in_order() {
        let names: Vec<&str> = owner_menu().iter().map(|(n, _)| *n).collect();
        assert_eq!(
            names,
            [
                "effort", "model", "modelauth", "newagent", "allow", "rename", "restart",
                "deploy", "dev", "broadcast", "job", "joblist", "multimsg", "reviewer", "menu"
            ]
        );
        let m = owner_menu();
        assert_eq!(m[0].1, "改 agent 預設 reasoning level (L1–L5)");
        assert_eq!(m[10].1, "[text] 設定定期任務，路由到當前 agent");
        assert_eq!(m[14].1, "顯示這個 topic agent 的快捷選單");
    }

    #[test]
    fn member_menu_is_the_original_list_in_order() {
        assert_eq!(
            member_menu(),
            vec![
                ("job", "[內容] 設定定期任務（例：每週整理這週的重點）"),
                ("joblist", "看這個主題的排程清單"),
                ("modelauth", "重新登入模型供應商"),
                ("model", "改 agent 用的 dispatcher / model"),
                ("effort", "改 agent 預設 reasoning level (L1–L5)"),
                ("multimsg", "連續傳多則訊息/檔案，一次送給 agent"),
                ("menu", "顯示這個 topic agent 的快捷選單"),
            ]
        );
    }

    #[test]
    fn member_menu_order_covers_every_member_listed_command() {
        let listed = CommandId::ALL.iter().filter(|c| c.spec().member_menu.is_some()).count();
        assert_eq!(listed, MEMBER_MENU_ORDER.len());
    }

    #[test]
    fn only_the_job_command_may_be_proposed_by_an_agent() {
        let proposable: Vec<CommandId> =
            CommandId::ALL.iter().copied().filter(|c| c.spec().agent_may_propose).collect();
        assert_eq!(proposable, vec![CommandId::Job]);
    }

    #[test]
    fn an_owner_only_command_is_never_proposable() {
        for c in CommandId::ALL {
            if c.spec().audience == Audience::Owner {
                assert!(!c.spec().agent_may_propose, "{}", c.keyword());
            }
        }
    }

    #[test]
    fn trace_is_in_no_menu() {
        assert!(owner_menu().iter().all(|(n, _)| *n != "trace"));
        assert!(member_menu().iter().all(|(n, _)| *n != "trace"));
    }
}
