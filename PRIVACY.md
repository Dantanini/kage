# Data handling for self-hosted instances · 自架資料說明

This source preview includes no hosted assistant. Each operator controls their installation. This describes the example and the decisions an operator must make before inviting anyone.

## Local example

The [local routing check](docs/guide/demo.md) uses synthetic messages, a temporary workspace and a fixed responder. It starts no bot and sends no model requests. Tool installation and package downloads can contact registries. Build caches and terminal output may remain on the machine.

## Connected instances

- Telegram handles messages and account identifiers. A configured operator can receive sender and chat IDs, topic IDs, text and attachments. Other group members may see the conversation. Roles control who may invoke an agent.
- Processing can leave messages, notes, attachments, session files, audit entries, scheduled work, logs and backups on the host. Treat the data directory and host account as sensitive. A separate directory alone does not prevent access by other processes running under the same account.
- The [pairing example](docs/START.md#what-stays-on-disk) stores the test token in a plaintext file with restricted permissions. It uses a fixed responder. Enabling a model client or integration can send prompts, selected context, files or tool results to additional providers. Inspect their settings, logging and retention before connecting them.
- Streamed text may be visible before final review. A pattern filter cannot guarantee secrecy. Use synthetic data when evaluating this preview.

## Before inviting users

Publish an accessible notice naming the operator, a private contact, purposes, data categories, recipients, storage locations, retention periods and deletion procedure. Review [Telegram's developer terms, section 4](https://telegram.org/tos/bot-developers) and configure the applicable policy through BotFather where required. This guide cannot specify the practices of a particular instance.

Users should contact their instance operator privately for access or deletion. The project cannot remove data from someone else's host. Operators should verify the requester, stop new ingestion where necessary, locate related records, review scheduled copies and backups, and report what was removed or retained and why. Handle Telegram and provider copies separately. No single expiry period or global deletion is promised. See [retiring the example](docs/START.md#what-stays-on-disk).

## 給架設者和使用者

本專案提供自架原始碼。本機分派測試使用假資料和固定回覆，建置時可能下載套件並留下快取。配對後 Telegram 會處理訊息，群成員可能看見對話。權限只控制誰能操作助理。串流內容可能在最終審查前顯示。

主機可能保存身分識別碼、對話、附件、筆記、工作階段、稽核紀錄、排程及備份。[配對範例](docs/START.zh-TW.md)將測試權杖以限制讀取權限的明文檔保存。接上模型或工具後，提示、部分上下文、檔案或工具結果可能送給其他服務。

開放前請告知營運者和私密聯絡方式、用途、接收方、保存位置與期限及刪除程序。依 [Telegram 開發者條款第 4 節](https://telegram.org/tos/bot-developers)確認實際適用的政策，必要時透過 BotFather 設定。

查閱或刪除資料請私下找該實例的營運者。營運者應確認身分，逐一處理紀錄、排程、備份及外部服務的副本，說明仍須保留的項目與原因。專案維護者無法代刪他人主機的資料。
