# Local checks · 本機檢查

[Home](../../README.md) · [中文首頁](../../README.zh-TW.md) · [Setup](../START.md) · [安裝指南](../START.zh-TW.md)

Use a regular account in a disposable x86-64 Linux environment. Follow setup first. Run the commands below from the extracted source directory. A first build may download packages. The checks use synthetic inputs. They start no bot and need no model, token or Telegram account.

先依安裝指南準備工具。在獨立的 x86-64 Linux 環境，用一般帳號進入解壓後的專案根目錄。首次建置可能下載套件。以下檢查使用假資料，不啟動機器人，也不需要模型、權杖或 Telegram 帳號。

Run the routing check first. It downloads the locked packages. The two Cargo commands after it start from an empty environment and compile offline. Proxy settings and other variables in your shell stay out of the build and the tests. If your shell sets `CARGO_HOME`, `RUSTUP_HOME` or `RUSTUP_TOOLCHAIN`, add each one after `PATH` in the same `NAME="$NAME"` form.

請先執行訊息分派檢查，它會下載鎖定版本的套件。之後兩道 Cargo 指令從空白環境開始離線編譯，終端機裡的代理設定與其他環境變數不會帶進編譯和測試。若終端機設定了 `CARGO_HOME`、`RUSTUP_HOME` 或 `RUSTUP_TOOLCHAIN`，請依 `名稱="$名稱"` 的寫法逐一加在 `PATH` 後面。

Budget about 4 GiB for all three checks. All three checks request short Cargo diagnostics. Cached warnings from earlier builds can still span multiple lines. Check the final test result and exit status. A warning by itself does not mean a test failed.

三項檢查合計建議預留約 4 GiB。三項檢查都向 Cargo 指定短格式。若沿用先前的編譯快取，仍可能看到多行警告。請看最後的測試結果與結束狀態，出現警告仍可能通過測試。

## Routing · 訊息分派

```sh
python3 -I examples/first_run.py demo
```

```text
Hello -> supervisor -> Demo received
Local demo passed. No real messages sent.
```

The [test](../../tests/first_run.rs) checks that an unregistered sender is rejected and that a registered sender reaches the supervisor in the same topic. The responder always returns the same text. A separate assertion checks a specific marker against the reviewer.

[測試](../../tests/first_run.rs)會確認未登記的帳號無法叫用助理，已登記帳號在同一話題能取得總管的固定回覆。審查器只另測一個指定字串，無法據此判定其他機敏內容都會被攔截。

## Worklist recovery · 工作清單接續

```sh
env -i HOME="$HOME" PATH="$PATH" CARGO_PROFILE_DEV_DEBUG=0 \
  cargo test --locked --offline -j 1 --message-format=short --test worklist_demo -- --nocapture
```

```text
final notes Done failures=0
final guide Blocked failures=3
final index Done failures=0
```

Expect one passing [test](../../tests/worklist_demo.rs) and exit code 0. The missing guide is intentional. The driver resumes from disk after its first failed check. It skips the completed notes, uses the two remaining retries for the guide and writes the index. The test interrupts the driver inside one process and substitutes the model, clock, verification command and report transport.

預期一項測試通過，結束碼為 0。[測試](../../tests/worklist_demo.rs)刻意讓指南缺檔。第一次檢查失敗後中斷，再從磁碟讀取進度。已完成的摘要不重寫，指南再試兩次後標記受阻，最後仍寫出索引。測試用暫存檔實際讀寫，在同一程序內中斷工作流程。模型、時鐘、驗收指令與回報管道由測試替代。

## Streamed text · 串流長文

```sh
env -i HOME="$HOME" PATH="$PATH" CARGO_PROFILE_DEV_DEBUG=0 \
  cargo test --locked --offline -j 1 --message-format=short --lib mention_cleanup_
```

Check the test count as well as the exit code. This preview has five matching tests. The [case study](streaming.md) describes the simulated transport and the assertions on message boundaries.

確認測試數量與結束碼。這版應有五項通過。傳送過程使用模擬物件，詳細分段條件見[工程案例](streaming.zh-TW.md)。

## Optional isolation check · 選用隔離檢查

```sh
python3 -I examples/first_run.py check
```

The expected output includes `Isolated reply OK`. This checks tools and the isolated responder. It does not establish live delivery. If isolation is unavailable, retain host protections, note the failed step and stop before pairing. See [troubleshooting](../START.md#troubleshooting).

預期顯示 `Isolated reply OK`。此步只檢查工具和隔離環境中的固定回覆程式。無法建立隔離時，請保留主機防護，記錄受限步驟並停止配對。實際 Telegram 收發、模型品質、主機重啟和正式資料復原均需另行驗證。
