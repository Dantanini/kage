# 從一台空白電腦到第一句回覆

[專案首頁](../README.md) · [文件索引](../INDEX.md) · [English](START.md)

kage 讓同一個 Telegram 機器人依話題找到不同的助理。先在電腦上送一則模擬訊息，看到 `Demo received` 就完成入門。想確認手機能收到回覆，再接一個獨立測試群。兩次都使用固定回覆，不用付費模型或模型帳號。

## 解壓縮與隔離檢查

在新目錄中只放一份原始碼壓縮檔。先比對提供者給的校驗值，確認一致再解壓。以下只需執行一次。從 Git 取得原始碼時，直接切換到含有 `Cargo.toml` 的專案根目錄。

```bash
tar -xzf kage-*.tar.gz && cd kage-*/
```

只做本機測試可以略過隔離檢查，直接從下方第 1 步準備工具。若要配對 Telegram，請先檢查隔離能力。

入門工具只支援 x86-64 Linux。ARM 主機請另用相容環境。先用發行版套件裝好 Python 3.10 以上與 Bubblewrap，再以預計配對的一般帳號進入解壓目錄執行以下指令。這一步不需要 Rust、Telegram 或權杖。

```bash
python3 -I examples/first_run.py isolation
```

這一步只試隔離中的固定回覆。若建立本機網路介面或掛載 `/proc` 失敗，請停止配對，保留系統防護。可換到全新的 Debian 13 虛擬機，或繼續做本機體驗。相同版本的系統也可能有不同的隔離限制。配對前仍須通過完整的 `check`。

## 1　準備工具

本機體驗可用 Debian 13 或 Ubuntu 24.04 的 x86-64 版，需 glibc。若也要試 Telegram，建議先用完整 Debian 13 虛擬機。先前一台 Debian 13 通過前檢，另一台預設 Ubuntu 24.04 卡在隔離權限。容器還受主機政策影響。入門工具需要 Python 3.10 以上。用一般使用者開啟終端機，只有安裝系統套件需要管理員權限。先挑一個自己能寫入、允許執行程式的目錄。

先用 `df -h . "$HOME"` 查看空間。只跑固定回覆建議預留 3 GiB。連同工作接續和串流測試，建議共預留 4 GiB。兩者均為估計值，實際用量依環境而定。第一次約 5 到 15 分鐘，也可能更久。編譯產物放在專案內的 `target/`，避開容量小的暫存區。若沒有 `sudo`，只請管理員協助裝下面的系統套件。

安裝編譯工具、Perl 與 OpenSSL 開發套件。只有要接 Telegram 才需要 Bubblewrap。

```bash
sudo apt-get update
sudo apt-get install -y build-essential perl pkg-config libssl-dev git ca-certificates python3 curl bubblewrap
```

尚未安裝 Rust 時，用一般帳號依照 [Rust 官方安裝頁](https://rust-lang.org/tools/install/) 安裝 rustup。重新開啟終端機或執行 `. "$HOME/.cargo/env"`。下方也有備用安裝方式。

匯出的原始碼包用 `rust-toolchain.toml` 固定使用 Rust 1.96.0。安裝 rustup 後，在專案內執行以下指令，確認工具鏈可用。若帳號尚無預設工具鏈，例如採用下方備用安裝方式，首次安裝可能將 1.96.0 設為該帳號預設。可用 `rustup show` 確認。下方的 export 只影響目前終端機和子程序。

```bash
rustup toolchain install 1.96.0 --profile minimal
export RUSTUP_TOOLCHAIN=1.96.0
rustc --version
cargo --version
```

若安裝網頁受阻，可在可信任的網路、全新的私人目錄中下載官方安裝程式並比對檢查碼。任何一步失敗就先停下。完成後回到解壓縮目錄重跑上面的四行。

```bash
base=https://static.rust-lang.org/rustup/dist/x86_64-unknown-linux-gnu/rustup-init
curl --proto '=https' -fsS "$base" -o rustup-init &&
curl --proto '=https' -fsS "$base.sha256" -o rustup-init.sha256 &&
sha256sum -c rustup-init.sha256 &&
chmod 700 rustup-init &&
./rustup-init -y --profile minimal --default-toolchain none &&
. "$HOME/.cargo/env"
```

## 2　在電腦上試一句話

在解壓目錄執行 `df -h . "$HOME"`。新編譯若目標磁碟剩不到 1.5 GiB，工具會在下載前停止。這道檢查只擋明顯不足，完整的本機檢查仍建議預留 4 GiB。若編譯曾中斷，工具會把已編譯的相依函式庫占用的空間算入估計。已有除錯執行檔時，會警告並允許重用快取。空間不足請在較大的磁碟重新解壓。工具固定使用專案內的 `target/`，會覆寫外部的 `CARGO_TARGET_DIR`。

```bash
python3 -I examples/first_run.py demo
```

首次會下載尚未快取的 Rust 套件，再以最多兩個工作並行編譯。可能要等幾分鐘，每 20 秒會顯示等候時間。按 Ctrl+C 可中斷，再跑相同指令可沿用已完成的編譯。模擬訊息留在本機。等到終端機出現以下兩行，就完成第一步。

```text
Hello -> supervisor -> Demo received
Local demo passed. No real messages sent.
```

[這項測試](../tests/first_run.rs)會建立暫時的助理資料，確認陌生帳號無法叫用助理、已登記的帳號能送出 Hello，並檢查示範用敏感字串會被攔下。結束後刪除暫時資料，保留編譯快取，不會有機器人在背景執行。**只想體驗就到這裡。**

### 公司網路或自訂憑證

瀏覽器能上網，Cargo 仍可能受阻。請先在自己的終端機設定可信任的代理與憑證。下載套件時會保留大小寫的 HTTP、HTTPS、ALL、NO 代理變數，以及 `CARGO_HTTP_PROXY`、`CARGO_HTTP_CAINFO`、`CARGO_HTTP_PROXY_CAINFO`。若沒設 Cargo 憑證，會依序嘗試 `SSL_CERT_FILE`、`CURL_CA_BUNDLE`。工具不會把這些環境變數帶進編譯或示範回覆。Cargo 自己的設定檔仍會生效，請用乾淨的帳號。

若下載失敗，確認時間、DNS、代理與憑證，在專案目錄用同一個終端機執行下列指令。第一行的詳細錯誤可能含私人資訊，請勿公開。第二行使用快取離線編譯。

```bash
cargo fetch --locked --target x86_64-unknown-linux-gnu &&
CARGO_NET_OFFLINE=true python3 -I examples/first_run.py demo
```

## 3 選用 Telegram 測試群

請在獨立、無管理權限的 Linux 測試帳號操作。家目錄應該是空的，沒有模型登入或既有機器人設定。先檢查系統是否支援隔離執行。

```bash
python3 -I examples/first_run.py check
```

看到 `Isolated reply OK` 再繼續。配對須能直接以 HTTPS 連到 `api.telegram.org`，不會使用 Cargo 的代理。`setup` 與 `start` 會拒絕 root 帳號和已有 `TELEGRAM_BOT_TOKEN` 或 `KAGE_V3_DATA_DIR` 的環境。請在自己的互動式終端機操作。若失敗可先使用本機示範，排除方式在下方。

1. 在 Telegram 找到 [@BotFather](https://t.me/BotFather)，送出 `/newbot`，依提示取名與設定帳號。保管好[測試權杖](https://core.telegram.org/bots/tutorial#obtain-your-bot-token)。用全新機器人，避免和現有服務搶收訊息。
2. 建立私人測試群，開啟「話題」，把機器人加入群組，另開一個名叫「實驗室」的話題。保留群組隱私模式，讓機器人可以傳訊息即可，無需給管理員權限。
3. 回到原始碼目錄執行下方指令。工具會先測試固定回覆，再以隱藏輸入的方式詢問權杖。只在終端機提示時貼上，不要把權杖放進聊天、網址、指令列或截圖。

```bash
python3 -I examples/first_run.py setup
```

4. 複製終端機顯示的整行配對指令，包含後方隨機碼。以自己的身分在「實驗室」傳一次，回到終端機按 Enter。不要用「一般」話題、轉傳或匿名管理員身分。
5. 工具會顯示機器人名稱、群組、使用者與話題編號。確認剛才是你在正確話題發送，才輸入大寫 `YES`。其他回答會取消。若有疑慮，先取消，改在只有你和測試機器人的新群組重試。

配對透過 HTTPS 呼叫 [getMe](https://core.telegram.org/bots/api#getme)、[getWebhookInfo](https://core.telegram.org/bots/api#getwebhookinfo) 和 [getUpdates](https://core.telegram.org/bots/api#getupdates)。工具最多讀取 100 筆待收更新來找出唯一符合的訊息，不顯示訊息全文、不清除 webhook，也不推進收件位置。啟動後若再收到這筆配對指令，程式會在記錄或派工前略過。

## 4　啟動、驗收與停止

設定完成後，機器人仍未啟動。要連線時才執行以下指令。

```bash
python3 -I examples/first_run.py start
```

保持終端機開著。在「實驗室」對機器人的啟動通知使用「回覆」，送出 `Hello`，預期會收到 **Demo received**。在 [Telegram 隱私模式](https://core.telegram.org/bots/faq#what-messages-will-my-bot-get)下，單獨傳一般文字可能收不到。測試訊息會送到 Telegram，請只用虛構內容。

測試停機補收時，請用終端機顯示的實際機器人帳號。在配對話題傳 `/hello@ExampleBot A`，收到回覆後按 **Ctrl+C**，等終端機回到命令提示。停機期間只傳一次 `/hello@ExampleBot B`，再執行 `start`。啟動前工具會透過 getMe 和未指定收件位置的 getUpdates，計算首批更新裡符合配對帳號、話題和 B 指令的筆數，讓訊息留待程式接收。

請確認 B 收到 **Demo received**。顯示 0 只代表首批沒有符合的 B，unknown 代表檢查失敗。若等 30 秒仍未回覆，另傳 `/hello@ExampleBot C` 確認重啟後的即時收訊。只有 C 收到回覆，補收測試仍未通過。

按 **Ctrl+C** 停止。下次回到同一資料夾執行 `start`。同一個權杖只啟動一份服務。工具能鎖住本機資料夾，無法偵測其他主機上的服務。匯出包可讀 [Cargo.toml](../Cargo.toml) 查版本。主倉版號由變更紀錄決定。這份預覽版查版號會在啟動服務前結束。舊版可能因未知參數啟動機器人，請勿用這招試舊版。

### 檔案存在哪裡

- `target/` 保存編譯產物，工具啟動的是 `target/debug/kage`。
- `~/kage-demo-data/` 是原始碼以外的私人資料夾。工具拒絕覆蓋舊資料。資料夾權限 `0700`，`.env` 權限 `0600`，含明文測試權杖，不要整包上傳 Git、雲端同步或貼到客服紀錄。
- `config.yaml` 記錄群組、擁有者與話題，擁有者具管理權限。`agents/supervisor/` 是助理的工作區。執行後可能另存稽核紀錄、訊息與工作階段。
- `reviewer/pii_patterns.yaml` 只攔截示範字串。[固定回覆程式](../examples/demo-reply.sh)會清空環境並在 Bubblewrap 執行。示範關閉模型分類與模型審查。測試中請勿切換模型、執行管理指令或連接整合服務。

要結束示範，先停止服務，再到 BotFather 撤銷測試權杖，把機器人移出群組。要重新配對，先把已停用的示範資料夾移到原始碼以外的私人位置，或換全新帳號。保留需要的紀錄，勿沿用正式環境的資料夾。

若要完全移除，撤銷權杖後先核對路徑，保留需要的檔案。只移除這次測試的 `~/kage-demo-data/` 和解壓縮的專案目錄（含 `target/`），保留其他專案、共用快取與系統套件。

## 故障排除

| 畫面或症狀 | 處理方式 |
| --- | --- |
| 缺少指令、cc、Perl 或 OpenSSL | 重看系統套件步驟。確認 `rustc --version`、`cargo --version`、`pkg-config --exists openssl` 能成功執行。 |
| 套件下載失敗 | 回到第 2 節「公司網路或自訂憑證」，保留 Cargo.lock，依序執行下載和離線測試。 |
| 編譯被系統終止 | 確認剩餘記憶體與磁碟，改用下方單工指令。 |
| Bubblewrap 執行失敗 | 確認 `/usr/bin/bwrap` 存在，系統採用合併的 /usr 佈局，允許一般使用者建立 user namespace，且資料夾允許執行。保留系統防護，改用相容的測試機或先做本機示範。 |
| `loopback` 或 `NETLINK_ROUTE` | 系統限制網路隔離，換完整虛擬機。 |
| `/proc` 或 `namespace` | 主機限制掛載或使用者命名空間，換相容的虛擬機或先用本機體驗。 |
| 找不到唯一配對訊息 | 重新執行 setup，使用新隨機碼和完整機器人帳號，在私人群組的新話題親自傳一次。待收訊息過多就使用新機器人。 |
| 401、webhook 或收件衝突 | 核對測試權杖，停止其他測試程序。若機器人正在供別的服務使用，另外建立測試機器人。 |
| 沒有啟動通知或回覆 | 查看終端機、網路、群組發言權限。從剛配對的帳號直接回覆啟動通知。 |
| 已有資料或設定被改過 | 若原設定完整，直接用 start。要重設時先停用舊機器人，私下保留舊資料。 |

單工執行相同的本機測試，成功時會看到 `Hello -> supervisor -> Demo received`。指令從空白環境開始，使用先前下載的套件離線編譯。終端機裡的代理設定與其他環境變數不會帶進編譯和測試。若終端機設定了 `CARGO_HOME`、`RUSTUP_HOME` 或 `RUSTUP_TOOLCHAIN`，請依 `名稱="$名稱"` 的寫法逐一加在 `PATH` 後面。

```bash
env -i HOME="$HOME" PATH="$PATH" CARGO_PROFILE_DEV_DEBUG=0 \
  cargo test --locked --offline -j 1 --test first_run -- --nocapture
```

## 另建獨立部署

`init-agent <名稱> [角色...]` 會在 `$KAGE_V3_DATA_DIR/agents/<名稱>` 建立助理工作區。請將變數指向獨立部署的資料根目錄，另行設定話題。精靈已自建 supervisor，使用精靈配對或啟動時，請保持這個變數未設定。

`examples/config.yaml` 的 `routing.classifier_model`（Gemini）指定路由分類模型，`routing.reviewer_model`（`gpt-5-codex`）指定選用的回覆審查模型。固定回覆模式會關閉兩者。填入名稱不會登入模型帳號。

## 接真實模型之前

只有示範回覆程式在 Bubblewrap 內執行。機器人主程序仍需要權杖和網路。一般模型 CLI 可能繼承環境變數，也能讀到同一帳號的檔案。原始碼和資料分開，無法阻擋同一帳號讀取資料。助理權限檔也不會把 Claude 的工具授權要求轉送到 Telegram。

請保留獨立的示範環境。使用真實模型前，先隔離各個模型、分類器、審查器和工具，只給必要的環境變數、登入資料與工作區，避免讀到服務權杖、執行資料和主機程序。以假資料驗證隔離，定義可送到外部的內容與審查規則，再閱讀[助理設定](AGENT_AUTHORING.md)、[排程與記憶](SCHEDULING.zh-TW.md)、[磁碟清理](DISK_CLEANUP.md)與[程式導覽](../INDEX.md#follow-a-request)。

### 在模型自己的環境登入

本機示範和 Telegram 固定回覆都免登入模型。只有另建真實部署時，才在自己控制的隔離環境安裝所選的 CLI。用實際執行該 CLI 的帳號親自完成登入。

- [Claude Code](https://code.claude.com/docs/en/cli-reference) 執行 `claude auth login`，在瀏覽器完成訂閱帳號登入。用 `claude auth status --text` 確認。
- [Codex](https://developers.openai.com/codex/cli/reference/) 執行 `codex login`，選 ChatGPT 登入。用 `codex login status` 確認。若主機沒有瀏覽器且帳號已開放[裝置登入](https://developers.openai.com/codex/auth/#login-on-headless-devices)，可用 `codex login --device-auth`。

驗證碼只輸入官方登入頁。不要轉傳授權網址、驗證碼、密碼或登入檔。登入後示範仍只回固定文字，請保留原設定。另建正式部署，設定所選模型的執行方式與權限後，先用假資料驗證各項功能。
