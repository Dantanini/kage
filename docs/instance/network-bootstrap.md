# 家庭 VM 安裝用網路

本階段讓已啟動的離線 `kage-family` 安裝 Ubuntu 套件。只放行已核對的 Ubuntu 公網端點與兩個外部 DNS；不是完整家庭聊天或任意網頁瀏覽網路。主服務帳號、登入、unit、既有 default 網路不變。

## 使用範圍

本頁與 `scripts/instance/` 的位址、網段、網卡及虛擬機名稱屬於一組固定部署範例。先確認環境相符且位址不衝突。設定不符時請停止，不要直接套用或停用檢查。初次試用請依[入門指南](../START.zh-TW.md)操作。

## 操作

以原本管理 libvirt 的帳號執行，不需將工具改成 root 或授予新的全域權限：

```sh
python3 scripts/instance/family_network.py plan --output /absolute/new/private-directory
python3 scripts/instance/family_network.py connect --plan /absolute/new/private-directory/plan.json
```

`plan` 只讀現有 VM/route 與外部公開 DNS/TLS，建立新的 0700 目錄。它以 HTTPS DNS 取得 archive.ubuntu.com / security.ubuntu.com 的 A 記錄，再逐一驗證該 IP 的 TLS 主機名稱憑證；不接受內網、loopback、CGNAT、metadata、multicast 或 IPv6。計畫一小時內才可 connect；未知欄位、VM 定義已變或 uplink 不再唯一/非實體網卡時停止。

`connect` 只管理 `kage-family-bootstrap` 網路、`kage-family-bootstrap-v2` filter 與固定 family MAC。依序定義/回讀防護、定義/回讀 NAT 網路、啟動網路、帶 filter 熱插固定網卡到 live/persistent VM；任何不符都停止，沒有未過濾的 fallback。既有同名配置若不一致則拒絕覆寫。新的 network 不自動開機；VM 本身不由這支工具開機或重啟。若 VM 沒有可熱插 PCI 插槽，需另外規劃只停止家庭 VM 的變更，不改成無防護連線。

網卡接上後，在 **guest console** 將產出的 `guest-netplan.yaml` 放到 `/etc/netplan/60-family-bootstrap.yaml`（0600）並 `netplan apply`。它用固定 MAC 找網卡、命名 family0，使用 192.168.250.2/24、gateway 192.168.250.1，關閉 DHCP、RA、link-local，DNS 為 1.1.1.1 / 9.9.9.9。主機上的 netplan 不操作。離線階段 mask 的 networkd-wait-online 可待正式網路設計再決定；其 mask 不會阻止 netplan 建立介面。

需要回到離線時：

```sh
python3 scripts/instance/family_network.py disconnect --plan /absolute/new/private-directory/plan.json
```

回復不受一小時期限影響；先確認 domain UUID、唯一網卡、MAC/network/filter/IP 都吻合，VM 運行時拆 family 網卡的 live/config；VM 關機時只拆 config，不對停止的 VM 呼叫 --live，保留磁碟與設定。失敗或部分接線也可使用此步；不刪其他網路、不清全域 firewall。沒有網卡的空 bootstrap bridge/filter 定義保留，可供管理員檢查；本工具不自動清除它們。若主機重開導致 manual network 未啟動，先對停止的 VM 執行 disconnect，便可回復無網卡的開機狀態。此安裝階段不承諾網路自動開機恢復。

## 防護與驗證範圍

- 原生 libvirt nwfilter 隨網卡套用，固定 IP 參數避免讓 guest 自行宣告身份。外送偽造 MAC/IP 丟棄；ARP 只允許固定 gateway 和 guest 之間的 request/reply。
- Ethernet 層本身只放 gateway ARP 與固定端點 IPv4/port：Ubuntu TCP80/443、指定 DNS TCP/UDP53 及相同端點來源埠的回程；其餘封包（含 IPv6/VLAN）丟棄。即使主機關閉 bridge-nf-call-iptables，也不會退化成全 IPv4 放行。另有相同 iptables 白名單與 libvirt 預設連線追蹤；追蹤需要主機 bridge netfilter 啟用，第二層目的地限制不依賴它。
- NAT 固定實體 uplink、停用 DHCP/主機 DNS，不使用現有 LAN bridge 或舊的 open network。每張 NIC 限制進出頻寬；不改主機 UFW/Docker/Tailscale 規則。
- 網路政策是「端點 IP 白名單」，不是 URL 過濾；同 IP 上其他服務若使用同埠，也在允許範圍。TLS 驗證/Ubuntu 套件簽章仍需由客戶端完成。DNS 被換成新 IP 時會失敗，不自動擴大放行範圍；DNS pin 或 uplink 輪替需管理員審核並更換原生定義；單純重新 plan 不會覆寫同名舊配置。本版本沒有自動更新或刪除定義的指令。
- bootstrap 不是長期連外政策。安裝驗證完成可拆網卡回離線；正式模型、Telegram、web 與外部備份端點要另行設定、測試。不要把此工具描述成已完成跨機還原或雲端部署。

目前已通過政策/流程測試、官方 XML schema 與真實 libvirt 未啟用定義的回讀核對。尚待接線後實測：Ubuntu HTTPS 正例、主機/LAN/Tailscale/metadata/任意公網/IPv6 拒絕、guest root 偽造來源、斷線回復。fixture 不能取代這些實機結果。

官方依據：[libvirt nwfilter](https://libvirt.org/formatnwfilter.html)（Ethernet 與 IP 層順序、預設方向性追蹤）、[libvirt network](https://libvirt.org/formatnetwork.html)（NAT 固定 dev、port isolation 不會自行隔離主機）。

## 訂閱模型與 Telegram 登入／聊天端點

`plan --profile chat` 產生 schema 2 計畫，僅固定服務端點 TCP443 與原來兩個 DNS 的53埠。schema 1 舊安裝計畫、預設 `plan` 仍只支援 Ubuntu。chat 使用獨立的 `kage-family-chat-v1` filter；兩種政策共用既有專用 NAT transport，因此網路名稱仍是 `kage-family-bootstrap`，名稱不代表現在套用哪個 filter。

端點為 `api.anthropic.com`、`claude.ai`、`platform.claude.com`、`auth.openai.com`、`chatgpt.com`、`ws.chatgpt.com`、`api.telegram.org`。HTTPS DNS 及每個 IPv4 pin 的主機名稱 TLS 驗證、固定 MAC/IP、ARP 範圍、Ethernet/IP 兩層封鎖、IPv6/VLAN 拒絕與原連線前後檢查皆保留。這是 IP/port 政策；同 CDN IP 的其他443服務也在可達範圍，不是逐網域防火牆。

先以**目前網卡所屬的計畫**拆線，再生成 chat 計畫，不直接覆寫正在使用的 filter：

```sh
python3 scripts/instance/family_network.py disconnect --plan /private/bootstrap-plan/plan.json
python3 scripts/instance/family_network.py plan --profile chat --output /private/new-chat-plan
python3 scripts/instance/family_network.py connect --plan /private/new-chat-plan/plan.json
```

撤回使用 chat 計畫的 `disconnect`，過期仍可拆線；錯拿 bootstrap 計畫時會拒絕，不會拆陌生政策的 NIC。沿用 guest 靜態 netplan 位址，不改主機服務或網路。這仍是手動、非自動開機的受限連線；需要另驗重啟恢復才可宣稱家庭版能無人值守常駐。

DNS/CDN 位址變動時可能無法登入或連線。本版不自動更新、也不覆寫同名但內容不同的既有 filter；必須離線重新核對配置，不能把 chat profile 本身改為全公網放行；要打開一般網頁請改用下一節的 web profile。額外的外部網頁、插件、模型供應商連接器與備份端點不包含在這個 profile。Claude 獨立環境使用 `DISABLE_UPDATES=1`、`ENABLE_CLAUDEAI_MCP_SERVERS=false`；不要為了略過可選下載而放寬主機邊界。

官方端點/登入依據：[Claude 網路要求](https://code.claude.com/docs/en/network-config#network-access-requirements)、[OpenAI 登入](https://learn.chatgpt.com/docs/auth)、[ChatGPT Codex 服務路徑](https://learn.chatgpt.com/docs/enterprise/connect-to-a-gateway)、[Telegram Bot API](https://core.telegram.org/bots/api#making-requests)。客戶端可能因新功能新增依賴，因此實際 guest 登入、TLS、Telegram `getMe` 與指定話題收發仍需驗收；XML/fixture 通過不是已上線。

## 查資料用的公網 HTTPS（web profile）

`plan --profile web` 產生 schema 2 計畫，使用獨立的 `kage-family-web-v1` filter，用於查閱公開網頁。它不釘選主機：對外放行 TCP 443 到任何**公網** IPv4，並保留原來兩個 DNS 的 53 埠。計畫的 `servers` 必須是空的，帶任何 pin 都會被拒絕。

放行之前，下列非公網範圍在 Ethernet 層雙向丟棄、IP 層再擋一次，所以主機端的橋接位址、家中區網、Tailscale、link-local／雲端中繼資料與多播仍然碰不到：`0.0.0.0/8`、`10.0.0.0/8`、`100.64.0.0/10`、`127.0.0.0/8`、`169.254.0.0/16`、`172.16.0.0/12`、`192.0.0.0/24`、`192.0.2.0/24`、`192.168.0.0/16`、`198.18.0.0/15`、`198.51.100.0/24`、`203.0.113.0/24`、`224.0.0.0/4`、`240.0.0.0/4`。固定 MAC/IP、ARP 範圍、IPv6/VLAN 拒絕與連線前後檢查和 bootstrap／chat 相同；不開 80，也不開 UDP 443。

代價：

- guest 內的資料多了外流的路（任何公網 HTTPS 目的地）；chat profile 只有模型與 Telegram 端點。
- agent 讀到的網頁是不可信內容，被網頁文字誤導的機會變大。
- 家裡對外的公網 IP 被當成一般公網位址：路由器若在該位址的 443 上有服務，guest 連得到。
- 主機隔離不變：這個 profile 沒有放行任何私有位址，也不改主機服務。

從 chat 切到 web 的做法與前一節相同，先用**目前網卡所屬的計畫**拆線：

```sh
python3 scripts/instance/family_network.py disconnect --plan /private/chat-plan/plan.json
python3 scripts/instance/family_network.py plan --profile web --output /private/new-web-plan
python3 scripts/instance/family_network.py connect --plan /private/new-web-plan/plan.json
```

驗收至少要在 guest 內確認：公網 HTTPS 連得上；主機橋接位址、區網位址、Tailscale 位址的 443 都連不上。要收回就用 web 計畫 `disconnect`，再接回 chat 計畫。

## Guest 服務啟動檢查

`scripts/instance/guest_preflight.py` 和 `kage-family.service` 是 **guest-only** 部署素材；不能裝在實體主機。將檢查器裝到 `/opt/kage-family/guest-preflight.py`，root 持有且不可由服務修改。檢查器允許多個明確話題，各自使用 `./agents/<名稱>`，相容自動建立的中文話題，名稱、話題ID、記憶路徑不能重複，不限制正常新增話題的數量，supervisor/fallback/kokoro必須指向已註冊的guest agent。初次驗收仍只允許精確owner角色，新增家人是另一次明確設定變更。

檢查器需要guest的`python3-yaml`套件，以safe loader接受一般YAML及JSON子集。`CLAUDE_BIN`/`CODEX_BIN`必須指向上述root持有的程式；每個話題只可選Claude/Codex或繼承預設，兩個CLI都要安裝。unit以`Restart=always`接住`/restart`的正常退出；管理員明確systemctl stop仍會停止。

保留KVM、非root服務帳號、guest私有HOME/data、root設定完成標記、已填Bot token、訂閱CLI與程式檔防呆。只有獨立模型登入、Bot身分/群組確認及連線驗收完成，管理員才建立 `/etc/kage-family/configured`（root持有，內容 `family-guest-configured`）並啟用服務。它不是guest root的安全邊界；實際邊界仍是主機KVM及網路政策。主服務換帳號/搬登入不是家庭版前置條件。
