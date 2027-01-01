# Kage · 影

[English](README.md) · [安裝](docs/START.zh-TW.md) · [程式導覽](INDEX.md) · [資料處理](PRIVACY.md)

Kage 是自架的 Telegram 群組助理。它依話題把訊息交給指定的助理，讓每個助理用自己的筆記接續工作。你可以在同一個群組整理會議決議、安排跟進時間，並在原話題收到提醒。

**Rust 原始碼預覽版 · v0.0.370-rc2 · x86-64 Linux**

## 能做什麼

以下各項都是選用功能，需要各自設定。下方的本機檢查用固定回覆驗證路由、傳訊者權限、一條回覆檢查規則、中斷接續與訊息分段，清單上其餘項目不在檢查範圍內。

- **一個話題一個助理**　論壇話題對應一個助理，各有自己的資料夾，放指令、技能和分層筆記。General 話題的訊息可以交給選用的分流模型判斷。[助理撰寫指南](docs/AGENT_AUTHORING.md) · [路由](src/router/)
- **三種模型用戶端**　支援 Claude Code、Codex、Gemini 的命令列用戶端，可逐一助理指定，也能用 `/model` 切換。用戶端支援時，回覆會邊寫邊顯示。[模型能力](src/bot/vendor.rs)
- **提醒與定期工作**　一次性提醒附「做完了、晚點再說、不做了」按鈕。定期工作由助理提議，有人按確認才建立。一次性工作可以等檔案出現、某個助理閒下來，或另一件工作結束後再開始。[排程指南](docs/SCHEDULING.zh-TW.md) · [排程器](src/cron/)
- **行事曆與信件**　助理看得到 Google 日曆的近期行程，新增、修改、刪除要有人按確認才會寫入。Gmail 只讀取，不寄信也不改信：定時給擁有者摘要，也能依要求找信。[行事曆](src/calendar/) · [信件](src/mail/)
- **步驟卡與選單**　助理可以把多步驟的事一次給一步，附按鈕。`/menu` 打開助理自己的選單，或共用的操作面板。[步驟卡](src/bot/step_cards.rs) · [操作面板](docs/QUICK_PANEL.md)
- **搜尋筆記**　`kage-search` 搜尋助理的筆記與對話紀錄，每一輪開始前可以先自動查一次。本機向量是選用的。[搜尋與自動檢索](docs/local-recall.md)
- **語音**　語音訊息在主機上轉成文字，回覆可以透過線上語音合成服務唸出來。即時通話的手機頁面預設關閉，需要付費的 API 金鑰。[語音訊息](src/bot/voice.rs) · [語音通話](src/voice_call/)
- **權限與檢查**　角色和每個助理的邊界決定誰能叫用它。回覆會對照維運者定義的規則掃描，稽核紀錄保存各項判斷。[邊界](src/router/boundary.rs) · [回覆檢查](src/reviewer/) · [稽核](src/audit/)
- **跟進與維護**　對未結問題的主動跟進預設關閉。每晚的維護工作可以輪替紀錄檔、同步倉庫、整理筆記並貼一份報告，磁碟空間偏低時會提醒。[主動跟進](src/proactive/) · [維護](src/cron/maintenance.rs) · [磁碟清理](docs/DISK_CLEANUP.md)

## 使用範圍

- **閱讀原始碼**　從下方的訊息流程和[串流案例](docs/guide/streaming.zh-TW.md)開始。只看文件不需要安裝。
- **本機測試**　按[安裝指南](docs/START.zh-TW.md)準備工具，再跑[本機檢查](docs/guide/demo.md)。測試使用假資料與固定回覆，無需帳號或權杖。
- **連接 Telegram**　另備測試機器人和私人測試群。[配對教學](docs/START.zh-TW.md#3-選用-telegram-測試群)使用固定回覆，只用來確認收發。
- **使用模型與排程**　另行設定[助理工作區](docs/AGENT_AUTHORING.md)、模型登入、可用工具與[排程](docs/SCHEDULING.zh-TW.md)。請先用假資料確認各項設定。

## 從一則訊息到回覆

![Telegram 訊息依話題和角色交給助理，再透過模型介面產生回覆。](docs/guide/flow.zh-TW.svg)

上圖是接上模型後的流程。本機測試直接輸入模擬訊息，使用固定回覆，略過 Telegram 與模型連線。測試群配對只加上 Telegram 收發。

[訊息流程](src/bot/pipeline.rs)辨識傳訊者與話題。[派送器](src/bot/dispatcher.rs)依照[模型能力](src/bot/vendor.rs)處理請求。[串流模組](src/bot/stream.rs)記錄已送出的文字，[回合狀態](src/bot/turn_status.rs)讓進度跟著最新一則訊息移動。

角色決定誰能叫用助理。群組成員仍可能看見彼此的訊息，串流文字也可能早於最終審查顯示。各助理有自己的工作目錄，同一系統帳號下的程式仍可能讀取其他目錄。接上外部模型前，請確認它能讀到哪些檔案、哪些內容會離開主機。

## 兩個工程決策

**長文送達後保留原分段。** 回覆送出後，移除內部指令可能改變段落長度。Kage 比對每段已送出的文字和訊息編號。若比對不符，就保留原文，放棄最後一次排版調整。[錯誤重現與回歸測試](docs/guide/streaming.zh-TW.md)

**工作中斷後從存檔接續。** [工作清單](src/cron/worklist.rs)保存每項結果和失敗次數。有設定驗收條件時，重試用盡的項目會標記為受阻，後面的工作仍能繼續。若在外部操作完成後、存檔之前中斷，接續時可能重做該操作。[測試範圍與預期結果](docs/guide/demo.md)

## 維護與授權

維護者決定架構、助理行為及驗收條件，負責審查與發布。AI 開發工具完成大部分程式實作，也協助測試及複審。本專案提供自架原始碼，沒有代管服務或固定維護時程。

[支援範圍](SUPPORT.md) · [私密通報](SECURITY.md) · [參與開發](CONTRIBUTING.md) · [社群守則](CODE_OF_CONDUCT.md) · [版本紀錄](CHANGELOG.md)

Kage 採 [MIT](LICENSE-MIT) 或 [Apache-2.0](LICENSE-APACHE) 授權。[第三方套件](docs/guide/dependencies.md)各有自己的條款。[致謝](README.md#license-and-acknowledgments)
