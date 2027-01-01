# 排程與夜間記憶維護

`cron/schedule.yaml` 定義所有排程。一般 job 會在指定時間 dispatch 一個 prompt 給某個 agent（或 `notify_only` 直接貼訊息）。除此之外還有一種 **maintenance job**：把「agent 在對話 turn 裡自己跑 `git pull` / `git status`」的成本從白天熱路徑移到每天半夜的系統級維護。

判別方式：job 只要帶 `maintenance:` 區塊就是 maintenance job，此時 `agent` / `prompt` / `notify_only` 會被忽略。維護動作用 kage 內建 cron 子系統實作（純 Rust + `git` CLI，不依賴 systemd / OS 排程器），所以同一份 schedule.yaml 在任何平台都能跑，時間與動作都可調。

```yaml
version: 1
jobs:
  - name: nightly-maintenance
    schedule: !daily_at "03:00"     # Asia/Taipei，可自由調整時間
    maintenance:
      agents: []                    # 空 = config.yaml 所有 agent；也可只列名單如 [財務, 旅遊]
      git_sync: true                # fetch + ff-only pull（工作區乾淨且落後才 pull）；整理回合後把還沒推的提交推上遠端
      log_rotate_kb: 200            # conversation-log.jsonl 超過此 KB 就輪轉；0 = 停用
      log_keep_tail_lines: 50       # 輪轉時活檔保留的尾行數（保護隔天 L0 最近幾輪）
      wake_agent: true              # 有未提交變更、或上次整理後有人講過話時，喚 agent 跑一次記憶整理 turn
      effort: 3                     # 維護 turn 的 effort（1..5）
      report: always                # always = 每晚都發；on_problem = 有問題才發（平靜的夜晚只寫 audit）
      credential_check: false       # true = 每晚請模型看當天新訊息有沒有帳密或金鑰，只在報告標記、不擋（預設關）
```

每晚對每個目標 agent repo 依序執行：

1. **log 輪轉**（先做，避免維護 turn 讀到肥 log）：`memory/conversation-log.jsonl` 超過 `log_rotate_kb` 時，尾 `log_keep_tail_lines` 行留在活檔，其餘 append 到 `memory/archive/conversation-log-YYYY-MM.jsonl`（用暫存檔 + rename 的原子寫法，行數守恆）。
2. **git 同步**：`git fetch` → 有 upstream、落後、且工作區乾淨才 `git merge --ff-only @{u}`。兩邊都有對方沒有的提交時回報「分岔」與各多幾筆。任何 conflict / 失敗只記入回報，不自動解。
3. **喚 agent**：`wake_agent` 開，而且 `git status --porcelain` 非空（有未提交變更）或上次整理之後有人對這個 agent 講過話時，dispatch 一個「沉澱每日層、更新週／月彙整、守 TLDR ≤2KB / SUMMARY ≤7KB、分主題繁中 commit、有 origin 就 push、絕不改 conversation-log.jsonl」的維護 prompt。單一 agent 失敗不中斷整批。「有人講過話」只算對話紀錄裡人送來的訊息（排程回合與 agent 自己的回覆不算），跟上次整理涵蓋到的時間比；工作區乾淨但當天有對話的 agent 也會被喚醒重讀當天對話。看到新的對話就先記成「欠整理」，整理回合完成才銷掉；回合失敗、逾時或當晚略過時，之後每晚都會再喚醒，直到整理完成。第一次執行（例如升級後第一晚）只往回看 24 小時，之後以紀錄為準。
4. **確認有沒有推上遠端**：整理回合結束後（或沒喚醒時）比對本機分支與遠端分支，只讀不動倉庫。還沒推上去的提交會寫進報告：幾筆、最舊的一筆是多久以前、原因（兩邊分岔、沒有設定上游分支、整理回合自己說的「未推送原因：…」）。這個檢查只看倉庫現況，所以每晚都會再列，直到推上去為止。算成問題（⚠）的條件：整理回合被要求推卻沒推、兩邊分岔、或最舊的一筆超過 20 小時；今晚才由 kage 提交、還沒有人有機會推的只列出來。沒有設定遠端的倉庫不檢查。agent 正在對話而略過維護的那晚也照樣檢查。
5. **kage 自己推一次**（`git_sync` 開著時；實際發生在第 4 步的檢查之前）：整理回合結束後，本機分支還有沒推上遠端的提交——整理回合自己沒推成的、或沒喚醒那晚 kage 提交的對話紀錄——由 kage 對目前所在的分支跑一次一般的 `git push`（只推這一個分支）。不強推、不跳過倉庫自己的 hook、不詢問帳密，120 秒沒完成就放棄，當晚不重試。只在分支有推送目的地、遠端沒有本機缺的提交時才推；兩邊分岔時不推，照第 4 步回報。推之前會讀要推出去的那些提交新增的內容（含合併提交本身多出來的、git 當成二進位的檔），有像金鑰的字串就整批不推，報告列出檔名（只認得固定格式的金鑰，一般密碼認不出來）。整理回合在回報裡寫「先不要推：原因」時，kage 不推並把原因寫進報告；這個要求跨夜有效（記在記憶倉的暫存檔 `memory/archive/.nightly-push-hold.json`，不進版本紀錄）：沒有喚醒整理回合、回合失敗或略過的晚上照樣不推，之後每次整理回合都會被告知哪一天要求過暫緩與原因；它在回報裡明寫「可以推了：原因」、或提出時所在的分支提交已經都在遠端時才解除，什麼都沒寫就繼續暫緩。沒推成、被擋下或被要求先不要推，都算問題（⚠），之後每晚再試、再列，直到推上去。agent 正在對話而略過維護的那晚不推。
6. **標記疑似帳密**（`credential_check: true` 才做，預設關）：當晚新增的、人送來的訊息，先用固定的金鑰格式比對，其餘每 40 則一批交給不能用任何工具的小模型判斷「有沒有真的可以拿來用的帳密或金鑰」（口語寫的密碼、清單上沒有的金鑰樣式也算）。只標記：報告多一欄「疑似帳密」，寫幾則與訊息時間，不寫訊息內容；對話紀錄照常保存與提交，什麼都不擋。模型不能用（額度用完、逾時、這個廠商沒有不給工具的呼叫）時，固定格式命中的照樣標記，其餘寫「幾則沒檢查」與原因，那幾則之後不會補看。這個檢查自己記對話紀錄讀到哪裡，當晚檢查做完才往前移：檢查到一半服務被重啟，下一次會重讀同一批；第一次執行只往回看 24 小時（起點在第一次嘗試時就記下，補跑不會往後移）。查到的結果跟位置一起存著，夜間報告送出後才清掉：報告送出前服務被重啟、或報告沒送到，之後每晚的報告會再帶一次（標「先前報告沒送到的」，最多留最近 7 筆）；agent 正在對話而略過維護的那晚也照樣帶。每則訊息最多看前 1,800 字；一個 agent 一晚最多看 200 段，超過的從最新的看起、較舊的只報數量。這一步在輪轉之前跑（趕在訊息被移進 archive 前讀）。目前只有 Claude CLI 有不給工具的呼叫：沒裝或沒登入時，開了這個設定每晚都會寫「沒檢查」。

全部跑完發一則總結到 `routing.supervisor_agent` 的 forum thread：每個 agent 一行（輪轉 / 同步 / 喚醒 結果），conflict 或失敗項目加 ⚠ 排在最前。每個動作同時寫入 audit（`kind = maintenance`）。記憶鏡像有檔案待檢視時，那一行放在報告最上面，列出檔名與連續幾晚。總結太長、一則訊息放不下時分成幾則送，每則開頭標 (1/N)。

| 欄位 | 型別 | 預設 | 說明 |
|---|---|---|---|
| `agents` | `[string]` | `[]` | 要維護的 agent 名單；空 = 全部 |
| `git_sync` | `bool` | `true` | 是否跟遠端同步：fetch + ff-only pull，以及整理回合後由 kage 把還沒推的提交推上遠端 |
| `log_rotate_kb` | `u64` | `200` | log 輪轉門檻（KB）；`0` 停用輪轉 |
| `log_keep_tail_lines` | `usize` | `50` | 輪轉時活檔保留的尾行數 |
| `wake_agent` | `bool` | `true` | 有未提交變更、或上次整理後有人講過話時，是否喚 agent 跑維護 turn |
| `effort` | `u8` | `3` | 維護 turn 的 effort（1..5，超界回落預設） |
| `report` | `always` \| `on_problem` | `always` | 夜間報告何時發送；`on_problem` 只在有步驟失敗、提交沒推上遠端、記憶鏡像需檢視、清理失敗（含該刪卻沒刪掉的項目）、登入失效或空間不足／讀不到時發，其餘記 audit `report_skipped` |

### 整理回合：併入既有檔、可當晚調整結構、程式量結果

整理回合的 prompt 另外要求：當天動到的主題先併進已經在講同一件事的檔（找不到才開新檔，並在索引留一行）；同一段內容在兩處都有時只留一份。分類不合用時可以當晚調整，只限「搬」與「併」：要拿掉的內容搬到 `memory/archive/` 並在原處留一行指標，不直接刪；當天沒有新內容或結構夠用就不動。有搬或併時，agent 回覆裡以「結構調整：」開頭的行會原樣列進報告。

跑了整理回合的那晚，回合結束、kage 代提交完之後，程式自己數三個數字寫進報告的「整理量測」一行（不靠 agent 自述，也不會把 agent 列為問題；同時寫 audit `tidy_metrics`）。三個數字都看同一批檔在回合結束後的現況：進了版本控制、不在任何 `archive` 資料夾或名稱以 `.` 開頭的資料夾裡的 `.md` 檔：

| 數字 | 定義 |
|---|---|
| 重複段落 | 每個檔切成段落（空行、標題、清單項目的開頭都算一段的結束），去掉清單符號、把連續空白壓成一格；60 位元組以上、文字與先前掃到的某一段**完全相同**的算一筆。三份相同算兩筆；改寫過的抓不到 |
| 沒被索引提到 | 索引＝任何資料夾的 `INDEX.md`，加上根目錄的 `TLDR.md`／`SUMMARY.md`／`CONTEXT.md`／`FULL.md`。不是索引的檔，檔名沒有出現在任何索引內文裡就算一個。只比檔名、不比資料夾；檔名外面包著粗體、斜體、刪除線、反引號、括號或連結都認得 |
| 淨刪行數 | 整理回合開始前的提交，到回合結束後這些檔的現況（還沒提交的修改也算）之間，刪掉的行數減新增的行數。在一般資料夾之間搬動不增不減；搬進 `archive` 算刪。記憶變多時顯示「淨增」 |

單檔超過 1 MiB 或一次掃描累計超過 64 MiB 的部分不讀，報告會註明只量了一部分。

## 排程型別（schedule）

| 型別 | YAML | 語意 |
|---|---|---|
| 每隔 N 秒 | `!interval_seconds 1800` | 每 N 秒；落後太多時直接補跑一次，不排隊補齊 |
| 每天定時 | `!daily_at "09:00"` | 台灣時間 (UTC+8) 每天 `HH:MM`；可搭 `weekdays` |
| 每月幾號 | `!monthly_on { day: 11, at: "04:30" }` | 每月固定幾號的台灣時間跑一次 |
| 一次性 | `!once_at "2026-08-15T04:30"` | 指定台灣時間跑一次，跑完自動停用 |

**`monthly_on`**：`day` 為 1..=31、`at` 為 `HH:MM`（台灣時間，同 `daily_at`）。**短月規則**：當 `day` 超過當月天數（例如 31 遇 2 月，或 31 遇 4/6/9/11 月的 30 天），該月改在**當月最後一天**同一時間跑——寧可提早一兩天，也不漏掉那個月。`next_due` 從 `last_run`（或程序啟動時間）往後推下一個符合的月份日時，跨年正確；若本月的 slot 已過但本月還沒跑過，會立即補跑。`monthly_on` 與 `weekdays` **互斥**（同時設定會載入失敗）。

```yaml
  - name: monthly-summary-11
    schedule: !monthly_on { day: 11, at: "04:30" }   # 每月 11 日 04:30 台灣時間
    agent: supervisor
    prompt: 整理本月的專案進度
```

**`once_at`**：一次性排程，值是台灣時間的完整日期時間——RFC3339 無時區字尾（`"2026-08-15T04:30"`，套 UTC+8 解讀），或帶明確 offset 的完整格式（`"2026-08-15T04:30:00+08:00"`）皆可。**射後自動失效**：觸發完成後，scheduler 把該 job `enabled` 改為 `false` 並記下 `fired_at`（觸發當下的台灣時間），寫回 `schedule.yaml`（沿用原子寫入）。job **不刪除**——留作紀錄，`/joblist` 會顯示 ⏸ 已完成於 `<fired_at>`。若指定時間已過但從未跑過（`enabled` 且無 `fired_at`），啟動後會立即補跑一次（同 `daily_at` 今日 slot 已過未執行的語意）。`once_at` 與 `weekdays` 也**互斥**。

例如月報還缺一份必要的文件，可安排在預計發布日之後補查。

```yaml
  - name: followup-example-0402
    schedule: !once_at "2030-04-02T05:00"   # 一次性；跑完 enabled→false + 記 fired_at
    agent: supervisor
    prompt: 檢查範例專案的更新，摘要變更並寫入月報
```

## 報告 HTML 渲染 (render_html)

定期報告（財務等）的文字版塞在 TG 訊息裡不好讀。job 加 `render_html: true`，kage 會在**最終文字輸出產生後**，請 sonnet 把內容用 Claude/Anthropic design 風格排成一份自包含 HTML（米白背景、赤陶重點色、圓角卡片、清晰表格、行動裝置優先），並**在文字版照常送出之後**，用 `send_document` 把 HTML 附件送到同一個 agent thread（caption「📄 <job名> 報告（HTML 版）」）。HTML 也寫進 `memory/briefs/<日期>/<HHMM>-<job名>-report.html`。

適用 **dispatch job**（`response.text`）與 **pipeline job**（最後一棒輸出）；與 `notify_only`、`maintenance` **互斥**（同時設定會載入失敗）。排版**忠實不增刪事實**，只重排結構讓人類好讀。整個渲染是**非致命**的：dispatch 失敗、輸出不是 HTML、寫檔或送檔失敗都只 warn + audit（`kind=render_html`），文字報告本體永遠先送達、絕不被渲染問題影響。`/joblist` 會在有開啟的 job 的模型行尾標「· 📄HTML」。

```yaml
  - name: 財務月報-0900
    schedule: !monthly_on { day: 1, at: "09:00" }
    agent: 財務
    prompt: 產出本月財務總結報告
    render_html: true             # 文字版之外，額外附一份 Claude 風格 HTML
```

## 模型與強度 (tier / model / effort)

job 什麼都不寫，就用那個 agent 跟人對話時的模型（`/model` 換了會跟著換），強度是排程預設 3。要別的，有三種寫法：

| 想要 | 寫法 |
|---|---|
| 輕一點或重一點 | `tier: 輕`／`中`／`重`（或 `light`／`normal`／`heavy`） |
| 一定跟對話同一個模型 | `model: same`，不用填 `dispatcher` |
| 固定用某個模型 | `dispatcher` 和 `model` 一起填；只填一個會被忽略 |

`effort`（1 到 5）可以跟任何一種一起寫。同時寫了好幾個時，模型以 `dispatcher`＋`model` 或 `model: same` 為準，強度以 `effort` 為準，`tier` 只補沒寫的那一半。`tier` 只對用 `prompt` 的 job 有效；工作清單是每一項自己的 `tier`；pipeline 的 stage 用自己的 `dispatcher`＋`model`＋`effort`。

```yaml
  - name: weekly-review-sat
    schedule: !daily_at "09:00"
    weekdays: [6]
    agent: reviewer
    tier: 重                      # 跟對話同一個模型，強度最高
    prompt: 整理本週的進度

  - name: page-check
    schedule: !interval_seconds 21600
    agent: reviewer
    tier: 輕
    model: same                   # 強度照「輕」，模型留在對話用的那個
    prompt: 看狀態頁有沒有變
```

三個等級在觸發的那一刻才換成實際的模型，看那個 agent 當時用哪一家：

| | 輕 | 中 | 重 |
|---|---|---|---|
| claude | `sonnet`，強度 2 | 對話的模型，強度 3 | 對話的模型，強度 5 |
| codex | `gpt-6-luna`，強度 2 | 對話的模型，強度 3 | 對話的模型，強度 5 |
| gemini | `gemini-3.5-flash` | 對話的模型 | 對話的模型 |

gemini 沒有強度可以調，所以預設的「重」跟「中」一樣。對話的模型如果不收最高強度，「重」那一輪會失敗（跟 `/effort` 選 L5 一樣）；用下面的 `schedule_tiers` 把強度調低。

要改這張表，在 `config.yaml` 加 `schedule_tiers`，只寫要改的那幾格，重啟後生效：

```yaml
schedule_tiers:
  claude:
    heavy: { model: opus }             # 「重」固定用 opus，強度維持 5
    light: { model: same, effort: 1 }  # 「輕」留在對話的模型，強度降到 1
  codex:                               # codex 的兩種接法共用這一段
    heavy: { effort: 4 }
```

`model` 可以寫型號表裡的名稱、這一家的完整型號（`claude-…`、`gpt-…`、`gemini-…`）、`latest`，或 `same`（對話的模型）。等級的鍵也可以寫 `輕`／`中`／`重`。拼錯的鍵、別家的模型、超出 1 到 5 的強度、給 gemini 寫強度，都會讓設定載入失敗：kage 不會啟動，錯誤會指出是哪一格。字首正確但那一家沒有提供的型號，載入時看不出來，那一輪會失敗並照平常回報。

agent 自己排的任務寫在標記裡：`[KAGE_SCHEDULE: in=2h, tier=輕, model=same, do=…]`。標記的 `model=` 只收 `same`。

## 交付語言檢查 (reply_language)

排程回合的回覆在送出前，由程式看它是不是用讀者的語言寫的。不是的話請模型改寫一次再送；是的話原樣送出，不多花任何呼叫。目標語言在 `config.yaml` 頂層設定，改完重啟生效：

```yaml
reply_language: zh-Hant           # 不寫＝zh-Hant（繁體中文）；en＝英文；off＝不檢查
```

- **怎麼判斷**：數字詞，不問模型。先拿掉程式碼區塊、行內程式碼、網址、路徑、檔名與識別字、全大寫縮寫和 `[KAGE_…]` 標記行，再數剩下的字詞（漢字兩個算一個詞）。其他語言的詞至少 20 個、而且目標語言的詞不到四分之一，才算不是。短訊息、連結清單、夾一段英文錯誤訊息的中文報告都不會中。只看文字種類，所以分不出繁體和簡體，也分不出英文和其他用拉丁字母的語言。
- **範圍**：一般排程（含回合中途先送出的段落）與 pipeline 的最後輸出。純提醒（`notify_only`）、kage 自己的通知、工作清單報告、夜間維護報告不檢查。一般對話不在範圍內。
- **改寫**：用不能動工具的單次呼叫（sonnet），只給它任務指示的前 4,000 字和要給人看的文字。排程、檔案、記憶這些標記在這之前就處理完了，附件清單不受影響；程式碼區塊和分段標記由程式抽出、改寫後放回原位。
- **核對一（程式）**：行數要跟原文一樣，然後逐行比（表格逐格比），所以漏掉一條、多出一句、數字跑到別列都看得出來。整則要是目標語言，每一行都不能明顯變短；每個數字連同正負號、百分號、資料大小單位（GB 這類），以及出現幾次都一樣（英文月份可以換成月份數字；noon 和十二以內用字寫的數字可以換成阿拉伯數字，反過來不行）；網址、檔案路徑與檔名、電子郵件、`--選項`、行內程式碼一字不差、次數也一樣。`read/write` 這種分不出是路徑還是一般用語的兩個字，可以換成中文說法，但不能冒出原文沒有的一組。
- **核對二（模型）**：程式沒找到問題的改寫，再用一次不能動工具的呼叫跟原文對照，看讀者會不會被告知不一樣的事：單位、倍數（billion 和億）、幣別、星期、上午下午、否定、名稱、漏掉、多出來或沒有翻的內容。回答不是「一樣」就不採用。改寫和這次對照合計最多等 2 分鐘。採用時，原文留在流水帳那一列的 `superseded_text`。
- **HTML 版**：`render_html` 用實際送出的文字排版（包含 kage 附在後面的說明），語言跟 `reply_language` 一樣（`off` 是繁體中文）。
- **失敗**：任一次呼叫叫不起來、逾時、任一次核對沒過、途中按了 ⏹，都照原文送出並在最後註明一行。只試一次，不重派。
- **本來就要別的語言**：任務指示要的就是翻譯、外文信或外文教材時，改寫那次呼叫會回報「保留」，原樣送出、不加註。改寫把整則原樣交回、而原文裡有目標語言的字時，再用一次不能動工具的呼叫問：不是目標語言的部分是不是全都是名稱（歌名、套件名、產品名這類）。回答「是」才原樣送出、不加註，例如中文底下一長串外文名稱；其他回答或問不到，就照原文送出並註明一行，例如只夾了幾個中文字的外文報告。這次呼叫跟改寫合計同樣最多等 2 分鐘。
- **紀錄**：每次觸發在服務 log 留一行（target `kage::reply_language`，`outcome` 是 `rewritten`／`kept`／`failed`，沒採用的原因在 `why`），用量記在該 agent 名下（`note` 是 `reply_language`）。

## 回合時限 (limit_minutes)

排程叫醒的回合預設最多跑 1 小時（對話是 3 小時）。需要更久或更短的 job 自己設 `limit_minutes`：

```yaml
  - name: weekly-review-sat
    schedule: !daily_at "09:00"
    weekdays: [6]
    agent: reviewer
    limit_minutes: 180            # 整數分鐘，10 到 720；缺省 60
    prompt: 整理本週的進度
```

pipeline 是每個 stage 各自的時限，worklist 是每一項每一次的時限；`maintenance` 不看這個欄位，固定最多 1 小時。時限到了還在動就多給 10 分鐘，沒動靜先問再停；worklist 沒有人可以問，直接停。寫了不能用的值（超出範圍、不是整數）時，那個 job 照預設跑並記一行 log，不影響其他排程。

agent 自己排的任務寫在標記裡：`[KAGE_SCHEDULE: in=5m, limit=3h, do=…]`。

## Job id 與一次性跳過

每個 job 有一個穩定的數字 `id`。載入 `schedule.yaml` 時，缺 `id` 的 job 會自動補號（目前最大 id + 1，從 1 起）並寫回檔案；已有 id 的永不更動，兩個 job 撞號會直接載入失敗。id 用來在 TG 短引用（如 `⏭ 跳過 #2`）且改名安全。

```yaml
version: 1
jobs:
  - name: morning-digest-0910
    id: 2                         # 缺省時自動補號並寫回
    schedule: !daily_at "09:10"
    weekdays: [1, 2, 3, 4, 5]
    agent: 財務
    prompt: 整理今天的待辦
```

想「一次性跳過」某個排程（例：颱風假想跳過明天的晨間報告），但不動 `enabled`（會忘記開回來），就用一次性暫停清單 `cron/pauses.yaml`。匹配鍵是 `(job_id, 台灣日期)`——該日**任何**觸發都會消耗一次，所以就算 scheduler 觸發稍有延遲也照樣跳過。命中後條目會從 `pauses` 移到 `consumed`（附上實際被跳過的 `skipped_at`），不刪除，方便日後查「那天為什麼沒跑」。檔案不存在 = 沒有任何暫停（不報錯，也不自動建檔）。

```yaml
version: 1
pauses:
  - job_id: 2
    date: 2026-07-16              # 台灣時間的日期
    reason: 颱風假
    created_by: owner
consumed:
  - job_id: 2
    date: 2026-07-16
    reason: 颱風假
    created_by: owner
    skipped_at: 2026-07-16T09:10:03+08:00
```

被跳過時，kage 會發一則簡短通知到該 job agent 的 forum thread（`⏭ #2 <name> 今日已依暫停清單跳過（原因：…）`），並寫入 audit（`kind = cron_paused`）。

`/joblist` 提供按鈕操作：每個 job 一顆「⏭ 跳過 #id」按鈕（算出下一次觸發的台灣日期寫入 `pauses.yaml`，`reason: 手動跳過`；同一 `(id, date)` 已存在就不重複寫），清單底部一顆「🔄 重新載入」按鈕（不重啟即重讀 `schedule.yaml`，供直接手動編輯檔案後套用；此路徑也會跑 id 補號）。每一則清單訊息（含每一頁、各分類、⏸、📁）最底下都有一顆「✖ 關閉」：只收掉那一則訊息（刪不掉的舊訊息改成一行「已關閉」並拿掉按鈕），不動任何排程；跟其他 `/joblist` 按鈕一樣只有 owner 能按。
