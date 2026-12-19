# MoDesk 自建 DERP 中继部署手册（tailcat 专用）

> 适用：为 MoDesk 加密隧道（tailcat / mesh tunnel）自建 DERP 中继节点
> 首次落地：2026-11-24，节点 `1.92.70.134`（Ubuntu 24.04，境内，未备案）
> 配套文件：`MoDesk-DERP-relay-config.json`（region 内联配置 / derp_map 模板）

---

## 1. 结论与适用范围

- tailcat 默认从 `https://tailcat.dev/derpmap.json` 取中继列表，节点全在境外（纽约/旧金山/法兰克福/东京），国内双端中继延迟高且不稳，因此自建。
- 自建只影响"中继兜底"路径，**不影响端到端加密**：DERP 只转发 WireGuard 密文，看不到内容（能看到元数据：公钥、流量大小、时序）。tailcat 的 `PresharedKey` 可进一步防止中继运营者入网。
- 接入采用 **A 方案：region 内联进 tc 地址**。被控端生成地址时自带 relay 信息，主控端零配置、不依赖任何外部 derpmap 服务。单节点场景最优；多节点需切 B 方案（见第 10 节）。
- 本文同时适用于新节点复制部署，替换 IP / RegionID / 端口即可。

---

## 2. 架构

```
被控端(MoDesk)  ── WireGuard over UDP(直连打洞) ──►  主控端(MoDesk)
      │ 打洞失败/受限网络时兜底                          ▲
      └────────── DERP over TLS(TCP 9347) ─────────────┘
                        │
                 derper @ 1.92.70.134
                 ├─ TCP 9347  TLS（自签 IP 证书 + CertName 指纹固定）
                 └─ UDP 3478  STUN（辅助 NAT 探测/打洞）
```

- derper **必须直连公网**，不能放 Nginx/LB/CDN/宝塔反代后面：DERP 在 TLS 内做协议升级（HTTP → 私有二进制协议），普通 HTTP 反代会破坏。
- 宝塔面板可以继续管理服务器，但**不要**用它给 DERP 配反代或 SSL；80/443 保持归宝塔即可。
- 未备案 + 境内：80/443 会被云厂商拦截，Let's Encrypt 的 HTTP-01/TLS-ALPN 也依赖 80/443，因此走**非标端口 + 纯 IP 自签证书**。

---

## 3. 前置条件与选型

### 3.1 服务器

| 项 | 要求 |
|---|---|
| 公网 | 固定公网 IPv4，有独立入站能力（NAT 型 VPS 不可用） |
| 系统 | Debian 12 / Ubuntu 22.04+（本次 Ubuntu 24.04.4） |
| 规格 | 2 vCPU / 1–2 GB 起；**内存 <1 GB 时编译会 OOM，必须本机交叉编译**（本次 768 MB） |
| 架构 | 记录 `uname -m`，决定 `GOARCH`（x86_64→amd64，aarch64→arm64） |
| 带宽 | 30 Mbps 起步可跑小规模；100 GB/月流量只够轻度中继，务必监控（见 8.3） |

### 3.2 端口

| 端口 | 协议 | 用途 | 备注 |
|---|---|---|---|
| 9347 | TCP | DERP over TLS | 避开 80/443（宝塔占用 + 未备案拦截）；可换任意高位端口 |
| 3478 | UDP | STUN | 不要限速；与 DERP 端口独立 |

> 云安全组和主机防火墙（UFW/firewalld）**两层都要放行**。本次实测：华为云安全组默认已放通，UFW 需手动加规则。

### 3.3 证书路线决策

| 条件 | 方案 | 启动参数 |
|---|---|---|
| 有已备案域名，80/443 可用 | Let's Encrypt 自动续期（**长期生产推荐**） | `-certmode letsencrypt -hostname derp.example.com -a :443 -http-port 80` |
| 无域名 / 未备案 / 80-443 被占 | 纯 IP 自签 + CertName 指纹固定（**本次采用**） | `-certmode manual -hostname <公网IP> -a :9347 -http-port -1` |
| 有公网 IP 且 80 可达、能连 Let's Encrypt | LE IP 证书（约 6 天短周期，自动续） | `-certmode letsencrypt -hostname <IP> -acme-ip-certs -acme-email you@example.com` |

> 自签证书由 derper **自动生成**（CN/SAN=IP，有效期 1 年），无需修改任何源码。启动日志会打印 derpmap 需要的 `CertName`。
> CSDN 上"改 cert.go 跳过证书校验"是旧做法，现已不需要，也不要再用 `InsecureForTests`。

---

## 4. 编译 derper

### 4.1 版本选择

与 tailcat 的 `go.mod` 中 `tailscale.com` 版本对齐，避免 DERP 协议差异：

```
tailscale.com v1.105.0-pre.0.20261118173401-6a92f86aceb2
```

即 commit `6a92f86aceb2`。新版本一般向后兼容，但排障时应先确认两端版本。

### 4.2 本机交叉编译（推荐，尤其服务器内存小）

Windows PowerShell 示例（Linux/macOS 同理改路径）：

```powershell
$go = 'D:\Data\github\.tools\go\bin\go.exe'   # 本机 Go 1.23，GOTOOLCHAIN=auto 会拉 1.27.4
$bd = 'D:\Data\github\.temp\derp-plan\build'
New-Item -ItemType Directory -Force -Path $bd, 'D:\Data\github\.temp\derp-plan\out' | Out-Null
Set-Location $bd
if (-not (Test-Path "$bd\go.mod")) { & $go mod init derpbuild }

$env:GOOS='linux'; $env:GOARCH='amd64'; $env:CGO_ENABLED='0'
$env:GOPROXY='https://goproxy.cn,direct'; $env:GODEBUG='http2client=0'
$env:GOTOOLCHAIN='auto'

# 关键：用 go get 包路径（不要用 mod tidy，会把 require 删掉）
& $go get tailscale.com/cmd/derper@v1.105.0-pre.0.20261118173401-6a92f86aceb2
& $go build -trimpath -o 'D:\Data\github\.temp\derp-plan\out\derper' tailscale.com/cmd/derper
```

要点与坑：

- **不要设 `GOBIN` 后 `go install` 交叉编译**：会报 `cannot install cross-compiled binaries when GOBIN is set`。用临时模块 + `go build -o`。
- **不要 `go mod tidy`**：空壳模块没有本地包引用，tidy 会删掉 `require tailscale.com`，导致 `no required module provides package`。必须用 `go get tailscale.com/cmd/derper@<版本>`。
- `CGO_ENABLED=0` 得到全静态二进制，不依赖 glibc，同 OS + 同架构任意发行版可直接复制运行。
- `GODEBUG=http2client=0` 绕过 goproxy.cn 的 HTTP/2 断流问题。

产物：约 26 MB 的 `derper`，`--version` 输出形如 `1.105.0-ERR-BuildInfo`（正常，无正式版本号）。

### 4.3 服务器原生编译（仅内存 ≥2 GB 时）

```bash
go env -w GOPROXY=https://goproxy.cn,direct
GOFLAGS=-p=1 GOMAXPROCS=2 GOTOOLCHAIN=auto \
  go install tailscale.com/cmd/derper@v1.105.0-pre.0.20261118173401-6a92f86aceb2
```

本次 768 MB 服务器上两次 `go install` 均因 OOM 静默失败（只留下 154 MB 模块缓存、二进制不存在），故改本机交叉编译。

---

## 5. 部署步骤

以节点 `1.92.70.134`、端口 `9347` 为例。

### 5.1 上传与目录

```bash
# 本地
scp derper root@1.92.70.134:/usr/local/bin/derper

# 服务器
chmod 0755 /usr/local/bin/derper
useradd --system --home-dir /nonexistent --shell /usr/sbin/nologin derper
install -d -o derper -g derper -m 0850 /etc/derp
```

### 5.2 systemd 单元

`/etc/systemd/system/derper.service`：

```ini
[Unit]
Description=Derper DERP relay (MoDesk)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=derper
Group=derper
ExecStart=/usr/local/bin/derper -c /etc/derp/derper.key -a :9347 -http-port -1 -hostname 1.92.70.134 -certmode manual -certdir /etc/derp -stun -stun-port 3478 -home blank
Restart=always
RestartSec=3
LimitNOFILE=1048576

[Install]
WantedBy=multi-user.target
```

参数说明：

| 参数 | 作用 |
|---|---|
| `-c /etc/derp/derper.key` | **非 root 运行必填**，否则启动即退出：`derper: -c <config path> not specified`（存 DERP 节点私钥，首次自动生成） |
| `-a :9347` | 监听地址；`-certmode manual` 时即使非 443 也走 HTTPS |
| `-http-port -1` | 关闭 80 端口（自签模式不需要 ACME） |
| `-hostname 1.92.70.134` | 纯 IP：自动生成 IP 自签证书，并跳过 SNI 校验 |
| `-certdir /etc/derp` | 证书目录（`<hostname>.crt/.key`） |
| `-stun -stun-port 3478` | 同时提供 STUN，提升打洞成功率 |
| `-home blank` | 首页空白；默认首页也可用 |
| `-verify-clients` | **不要加**：需要本机 tailscaled 接入同一 tailnet，tailcat 场景不适用 |

### 5.3 启动与防火墙

```bash
ufw allow 9347/tcp comment 'derp-relay'   # 必须与 -a 的端口一致
ufw allow 3478/udp comment 'derp-stun'
systemctl daemon-reload
systemctl enable --now derper
systemctl is-active derper
ss -lntup | grep -E ':(9347|3478)\b'
```

### 5.4 抓取 CertName

```bash
journalctl -u derper --no-pager -n 30 | grep -A1 'self-signed certificate'
```

输出示例：

```
Using self-signed certificate for IP address "1.92.70.134". Configure it in DERPMap using:
  {"Name":"custom","RegionID":900,"HostName":"1.92.70.134","CertName":"sha256-raw:0835...c85"}
```

把 `CertName` 写入 region / derpmap 配置。**这是纯 IP 方案能被客户端信任的唯一依据，必须准确。**

---

## 6. 验收

### 6.1 基础检查（服务器本机）

```bash
# 首页应 200（-home blank 为空白页）
curl -sk -o /dev/null -w 'home=%{http_code}\n' https://127.0.0.1:9347/

# DERP 端点应 426（要求协议升级），不是 200
curl -sk -o /dev/null -w 'derp=%{http_code}\n' https://127.0.0.1:9347/derp

# 证书
openssl s_client -connect 1.92.70.134:9347 </dev/null 2>/dev/null \
  | openssl x509 -noout -subject -dates
```

### 6.2 外部连通性

```bash
# TCP/TLS（从任意外网机器）
curl -sk -o /dev/null -w '%{http_code}\n' https://1.92.70.134:9347/
```

STUN 需用**符合 tailscale 私有变体**的包，否则服务端会把包判为 `not_stun` 静默丢弃，看起来像"端口没放行"（本次排查踩过）。附录 A 提供了可直接运行的 Python 探测脚本，成功标志：收到 `type=0x0101` 响应。

### 6.3 tailcat 链路验证

```bash
# 在能访问服务器的机器上
tailcat ping <tc地址>          # 输出应出现 via DERP(cn-modesk)
tailcat perf --via-derp ...    # 强制走中继测吞吐
```

MoDesk App 内 tailcat 日志被 `internal/capi` 设为 `logger.Discard`，优先用 tailcat CLI 验链路；必要时临时在调试构建中放开日志。

### 6.4 监控计数

```bash
# /debug 仅允许 localhost（自建无 Tailscale IP），必须本机执行或 SSH 隧道
curl -sk https://127.0.0.1:9347/debug/vars | python3 -c \
  'import json,sys; d=json.load(sys.stdin); print(json.dumps(d.get("stun",{}),indent=1))'
```

`stun.counter_requests.success` 随探测增长即正常；`not_stun` 持续增长说明客户端/探测包不合规。

---

## 7. tailcat / MoDesk 接入（A 方案）

### 7.1 region 内联 JSON

```json
{
  "RegionID": 900,
  "RegionCode": "cn-modesk",
  "RegionName": "MoDesk China Relay",
  "Nodes": [
    {
      "Name": "900a",
      "RegionID": 900,
      "HostName": "1.92.70.134",
      "CertName": "sha256-raw:0835119a8624f9c5166c54610f58c981539b4c4e803457b74eaf44a426611c85",
      "IPv4": "1.92.70.134",
      "DERPPort": 9347,
      "STUNPort": 3478,
      "CanPort80": false
    }
  ]
}
```

> 换节点部署时，把 `HostName` / `IPv4` / `DERPPort` / `STUNPort` / `CertName` / `RegionID` 替换为该节点的实际值；端口必须与 derper 的 `-a`、`-stun-port` 一致（本次为 9347 / 3478）。

字段要点：

- `HostName`：纯 IP 方案直接填 IP；域名方案填域名。
- `CertName`：**纯 IP 自签必填**；域名 + LE 可省略。
- `DERPPort`：不填默认 443，非标端口必须显式写。
- `STUNPort`：与 `-stun-port` 一致。
- `IPv4`：建议必填，避免客户端依赖 DNS。
- `RegionID`：900+ 段，避开官方 301–304；**每个单节点 region 用唯一 ID**。

### 7.2 MoDesk 代码接入点

- `src/tailcat.rs::ensure_tunnel_serve`：`tc_server_new` 的 config 由 `"{}"` 改为合并 `"region": { ... }`（可与 `key`、`preshared_key`、`allowed_clients` 并存）。
- `src/tailcat.rs::ensure_tunnel_forward`：**无需改动**。主控端解析地址中内联的 region，按 `HostName + DERPPort + CertName` 连 relay。
- 配置建议做成内置默认值 + 可覆盖项；如新增 UI，按项目规则同步 7 种 i18n。
- 生成地址会因内联 region 而变长，属预期；改动 relay 参数需要重新生成 key/地址。

### 7.3 备用：derp_map_url（B 方案）

多节点或需要集中变更时，托管一份 JSON（`{"Regions": {"900": {...}}}`），两端配置：

```json
{ "region_id": 900, "derp_map_url": "https://static.example.com/tailcat/derpmap.json" }
```

注意：tailcat 有 **1 小时 map 缓存 + ETag 重验证 + 失败回退旧 map**，改 map 不会秒生效。`derp_map.json` 可放对象存储/独立静态站点，**不要**用反代代理 `/derp`。

---

## 8. 运维

### 8.1 日常

```bash
systemctl status derper
journalctl -u derper -f
```

升级：替换 `/usr/local/bin/derper` → `systemctl restart derper`。建议与 MoDesk 客户端 tailcat 版本同步升级。

### 8.2 证书续期（纯 IP 自签）

证书有效期 1 年（本次到 2027-11-24）。续期 = 换证书 = **CertName 变化**：

```bash
systemctl stop derper
rm -f /etc/derp/1.92.70.134.crt /etc/derp/1.92.70.134.key
systemctl start derper
journalctl -u derper -n 10 | grep CertName   # 取新指纹
```

然后更新 region 配置并发布新版本客户端。到期前 30 天处理，避免旧客户端 TLS 失败。

> 长期生产建议改用已备案域名 + Let's Encrypt，可自动续期、免去此流程。

### 8.3 容量与成本

- DERP 只在中继时耗带宽；1080p 办公单会话约 1–3 Mbps，10 并发峰值 30–80 Mbps。
- 30 Mbps / 100 GB 套餐适合轻度使用：**100 GB 折合约 9 小时满速中继**，务必监控 `/debug/vars` 的字节计数与云厂商流量告警。
- 若中继占比长期偏高，先优化打洞（STUN、双端网络），而不是直接加带宽——DERP 本应是兜底。
- 单进程转发能力足够（只转发密文，不做加解密），瓶颈通常在带宽与云厂商限制。

### 8.4 安全

- 防白嫖现实手段：非标端口 + 安全组限制来源 + 限速（`-rate-config`，实验性）+ 监控告警。
- `-verify-clients` 不适用于 tailcat；`-verify-client-url` 需自建准入服务，且要先验证 tailcat 客户端是否上报 NodePublicKey，不要直接当生产鉴权。
- 不要限速 UDP 3478、不要限出站、不要在 derper 前放会吞 RST 的防火墙。
- `/debug/` 仅 localhost 可访问，远程排障用 SSH 隧道。

---

## 9. 故障排查表（本次实战沉淀）

| 现象 | 根因 | 处理 |
|---|---|---|
| `derper: -c <config path> not specified` 后退出 | 非 root 运行未指定 `-c` | systemd 增加 `-c /etc/derp/derper.key` |
| 服务器上 `go install` 无报错但二进制不存在 | 内存不足 OOM | 本机交叉编译后上传 |
| `cannot install cross-compiled binaries when GOBIN is set` | 跨平台 + GOBIN | 改 `go build -o` |
| `no required module provides package tailscale.com/cmd/derper` | `go mod tidy` 删了 require | 用 `go get <包>@<版本>` 后 build |
| STUN 探测超时，但 `/debug/vars` 的 `not_stun` 增长 | 探测包不符合 tailscale 私有 STUN（缺 SOFTWARE=tailnode / FINGERPRINT / CRC 范围不同） | 用附录 A 脚本，或直接用 tailcat 客户端验证 |
| 外部 TCP 超时 | 安全组或 UFW 未放行 | 两层都检查；`ss -lntup` 确认监听 |
| 客户端 TLS 失败 | `CertName` 未填/填错，或证书已续期 | 用日志中最新 `sha256-raw:` 值 |
| 改 derpmap 不生效 | 1 小时缓存 | 等待 TTL 或重启客户端 |
| 双端连不上 | 一端用自建 region、另一端仍用官方 map | 保证被控端地址内联自建 region（A 方案） |
| 宝塔反代后 DERP 不可用 | DERP 在 TLS 内协议升级 | 去掉反代，端口直连 |

---

## 10. 部署新节点（复制清单）

1. 记录 `uname -m`、公网 IP、可用端口；确认内存是否支持本机编译。
2. 决策证书路线（有备案域名优先 LE）。
3. 按第 4 节编译（或直接复制同架构已有二进制——静态、无依赖）。
4. 按第 5 节部署，**改 4 处**：`-a` 端口、`-hostname`、systemd 内 `-certdir`（可复用路径）、UFW 规则。
5. 抓 `CertName`。
6. 分配**新的 RegionID**（如 901/902…），生成该节点的 region JSON。
7. 验证：`/` 200、`/derp` 426、外部 STUN 0x0101、tailcat `ping` 显示 `via DERP(<regionCode>)`。
8. 多节点说明：
   - 推荐"多个单节点 region"而非同 region 多节点（同 region 多节点需要 `-mesh-with` + `-mesh-psk-file`，复杂且需互相 mesh）。
   - **A 方案地址最多内联 1 个 region**，多节点必须切 B 方案（`derp_map_url`），由客户端按延迟选节点。
   - 不要在同一 IP 上跑多个 DERP 节点。

### 部署后检查清单

- [ ] `systemctl is-active derper` = active，`enable` 已设置
- [ ] `ss -lntup` 可见 TCP DERP 端口与 UDP 3478
- [ ] 本机 `curl /` = 200，`/derp` = 426
- [ ] 外部 TCP/TLS 可达，证书指纹与日志一致
- [ ] 外部 STUN 收到 `0x0101`
- [ ] UFW + 云安全组双放行
- [ ] `CertName` 已写入 region 配置
- [ ] tailcat `ping` 显示经自建 region 中继
- [ ] 流量/内存告警已配置

---

## 11. 本次部署记录（2026-11-24）

| 项 | 值 |
|---|---|
| 节点 | `1.92.70.134`（Ubuntu 24.04.4，2 vCPU / 768 MB，华为云） |
| 同机服务 | 宝塔面板（nginx 占 887/80/443）、RustDesk hbbs/hbbr（21114–21119）、MySQL |
| derper 版本 | tailscale `6a92f86aceb2`（v1.105.0-pre，与 tailcat go.mod 对齐） |
| 二进制 | 本机交叉编译 `linux/amd64`，`CGO_ENABLED=0`，约 26 MB，静态 |
| 监听 | TCP **9347**（TLS）、UDP **3478**（STUN） |
| 证书 | 纯 IP 自签，2027-11-24 到期 |
| CertName | `sha256-raw:0835119a8624f9c5166c54610f58c981539b4c4e803457b74eaf44a426611c85` |
| systemd | `derper.service`，User=derper，Restart=always，开机自启 |
| 防火墙 | UFW allow 9347/tcp、3478/udp；云安全组默认放通 |
| 验证 | 外部 TCP TLS 200 / `/derp` 426 / STUN `0x0101` success=1 |

---

## 附录 A：tailscale 变体 STUN 探测脚本

用途：验证 UDP 3478 从外网可达。tailscale 的 STUN 实现有三条私有要求，缺一即被静默丢弃（计入 `not_stun`）：

1. 必须带 `SOFTWARE` 属性且值等于 `tailnode`（否则 `ErrWrongSoftware`）；
2. 必须以 `FINGERPRINT` 属性结尾（否则 `ErrNoFingerprint`）；
3. CRC32 覆盖范围是 `header + SOFTWARE 属性`，**不含 FINGERPRINT 属性头**（与 RFC 5389 不同）。

```python
import socket, struct, os, zlib

HOST, PORT = "1.92.70.134", 3478

def stun_req():
    software = b"tailnode"
    body_len = 4 + len(software) + 8
    txid = os.urandom(12)
    header = struct.pack(">HHI", 0x0001, body_len, 0x2112A442) + txid
    sw = struct.pack(">HH", 0x8022, len(software)) + software
    crc = zlib.crc32(header + sw) ^ 0x5354554E      # 不含 FINGERPRINT 属性头
    return header + sw + struct.pack(">HH", 0x8028, 4) + struct.pack(">I", crc)

s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.settimeout(5)
s.sendto(stun_req(), (HOST, PORT))
data, addr = s.recvfrom(2048)
print("resp type=0x%04x len=%d from=%s" % (struct.unpack(">H", data[:2])[0], len(data), addr))
# 期望：resp type=0x0101 ... 即 STUN Binding Success
```

> AI生成
