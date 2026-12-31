<p align="center">
  <img src="assets/logo/batchx-logo.svg" alt="logo batchx" width="128">
</p>

<h1 align="center">batchx</h1>

<p align="center">
  <b>Mười hai file. Một lệnh gọi. Được cả hoặc không gì.</b><br>
  Agent viết code sửa nhiều file trong một request. Mọi chỗ sửa được kiểm trước khi ghi byte đầu tiên.<br>
  <sub>CLI và MCP server, một binary Rust, không cần API key.</sub>
</p>

<p align="center"><a href="README.md">English</a> · Tiếng Việt</p>

<p align="center">
  <a href="https://github.com/LuuKhoaHoc/batchx/actions/workflows/ci.yml"><img src="https://github.com/LuuKhoaHoc/batchx/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://crates.io/crates/batchx"><img src="https://img.shields.io/crates/v/batchx" alt="crates.io"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue" alt="giấy phép MIT"></a>
</p>

<p align="center">
  <a href="https://cdn.jsdelivr.net/gh/LuuKhoaHoc/batchx@a884af144a300dc8d1b129b314cb4e1a0ccb8645/assets/demo/batchx-vi.mp4"><img src="assets/demo/batchx-vi.webp" alt="batchx sửa 12 file trong một request: 2 lượt model thay vì 13; một mốc bị lệch thì không file nào được ghi" width="960"></a>
  <br>
  <sub><a href="https://cdn.jsdelivr.net/gh/LuuKhoaHoc/batchx@a884af144a300dc8d1b129b314cb4e1a0ccb8645/assets/demo/batchx-vi.mp4">Xem phim 44 giây có tiếng</a> · nhạc: “Tech Live”, Kevin MacLeod (incompetech.com), <a href="https://creativecommons.org/licenses/by/4.0/">CC BY 4.0</a>, chỉnh nhịp 124 → 120 BPM và trộn thêm tiếng động</sub>
</p>

Số trong phim là một lần đo riêng ngày 31/12/2026 (batchx 0.5.5, `cx/gpt-6-luna`, mỗi cách 24 lần, `bench/agent_eval.py --suite hard --only bulk --arms edit,native`): 2 lượt và 4,7k token, đúng 22/24, so với 13,1 lượt và 20,9k token, đúng 24/24, khi dùng tool file có sẵn. Phần chữ bên dưới dẫn lần đo đã công bố trước đó.

Agent của bạn đang đổi tên một thứ trong mười hai file. Lần sửa thứ tám trúng một dòng đã thay đổi từ lúc agent đọc, và giờ một nửa repo mang tên mới. Các coding agent thường làm kiểu đó: mỗi lệnh gọi tool một file, mỗi chỗ sửa một lượt model, hỏng thì phải dọn. batchx biến cả thay đổi thành một giao dịch.

- **Một lệnh gọi, nhiều file.** Mười hai chỗ sửa một dòng trong mười hai file tốn 2 lượt model và 3,6k token khi agent dùng `apply` làm tool sửa, so với 13 lượt và 20,2k khi dùng `str_replace` có sẵn (thêm cả `probe`: 3,1 lượt, 8,5k). Một model, một repo, qua MCP: [số đo](bench/README.md#agentic-loop-after---surface-core).
- **Được cả hoặc không gì.** Mọi mốc được kiểm trước khi ghi byte đầu tiên. Mốc cũ, mơ hồ hoặc chồng nhau thì hủy cả lô và chỉ ra dòng có lẽ bạn muốn nói tới.
- **Trình kiểm của bạn có tiếng nói cuối.** Chạy `prettier`, `tsc` hay test trên đúng các file vừa đụng, ngay trong lệnh gọi đó. Nếu rớt, `on_verify_fail: "revert"` trả file về như cũ (mặc định khi dùng qua MCP).

[Xem chạy thử](#xem-chạy-thử) · [Cài đặt](#cài-đặt) · [Nối agent của bạn](#nối-agent-của-bạn) · [Benchmark và đánh đổi](#benchmark) · [Tài liệu tham chiếu](docs/reference.md) (tiếng Anh)

## Xem chạy thử

Hai file, một số cổng. Agent gửi một request; ở đây nó gõ sai một mốc:

```bash
mkdir demo && cd demo
printf 'port=80\n' > config.txt
printf 'export const port = 80;\n' > server.ts

batchx apply <<'EOF'
{"edits":[
  {"file":"config.txt","ops":[{"old":"port=80","new":"port=443"}]},
  {"file":"server.ts","ops":[{"old":"export const prot = 80;","new":"export const port = 443;"}]}]}
EOF
```

Không file nào được ghi, kể cả chỗ sửa đúng của `config.txt`, và câu trả lời chỉ vào đúng dòng (exit code `2`, output đã định dạng):

```json
{
  "status": "aborted",
  "files_written": 0,
  "errors": [{
    "file": "server.ts", "op": 0, "kind": "count_mismatch", "expected": 1, "actual": 0,
    "missing_line": "export const prot = 80;",
    "nearest": { "line": 1, "text": "export const port = 80;", "ratio": 0.96 },
    "hint": "anchor line not found: see `nearest` (line numbers follow earlier ops in this file)"
  }]
}
```

Sửa lỗi gõ và thêm một trình kiểm sẽ rớt. File được ghi, lệnh kiểm chạy, rồi file quay về như cũ (exit code `3`):

```bash
batchx apply <<'EOF'
{"on_verify_fail":"revert","edits":[
  {"file":"config.txt","ops":[{"old":"port=80","new":"port=443"}]},
  {"file":"server.ts","ops":[{"old":"port = 80;","new":"port = 443;"}]}],
 "verify":["grep -q 8080 server.ts"]}
EOF
# {"status":"verify_failed","files_written":0,"replacements":2,"reverted":2,"verify":[{"cmd":"grep -q 8080 server.ts","exit":1}]}
```

Với trình kiểm đạt (`grep -q 443 server.ts`), cùng request đó trả về một dòng ngắn, và `after_tags` cho agent sửa tiếp mà không phải đọc lại file:

```json
{"status":"applied","files_written":2,"replacements":2,"verify":[{"exit":0}],"after_tags":{"config.txt":"fb83e6241b3d19dc","server.ts":"9fb21d2265e0a7e8"}}
```

Thêm `"dry_run": true` vào request bất kỳ để xem unified diff trước.

## Bạn có gì

- **Probe.** Git status, liệt kê thư mục, đoạn dòng, tìm kiếm theo phạm vi, outline chỉ có định nghĩa và diff của working tree trong một lệnh có giới hạn, để agent trả lời cả bộ câu hỏi mà không tốn mỗi lượt cho một lần đọc.
- **Apply.** Mốc nguyên văn, khoảng dòng (`from`/`to`/`lines`), regex có giới hạn, sửa theo hashline, dạng gọn `each` và `replace`, và tạo, xóa hay đổi tên file trong cùng một lô.
- **Thử lại rẻ.** `apply` thất bại trả `retry` và con trỏ `at` cho từng lỗi; `{resume, patch}` sửa một số đếm hay một lệnh mà không gửi lại cả payload. `count: "all"` và `word: true` đổi tên mà không phải đếm, `partial: true` ghi những file đã qua kiểm, và request viết gần đúng được đọc và báo lại thay vì bị từ chối. `batchx stats` cho biết tỷ lệ thành công ngay lần đầu và lượng payload phải gửi lại sau lỗi, từ nhật ký chỉ có metadata.
- **File cấu hình.** `set` và `delete` theo JSON Pointer cho JSON, JSONC, TOML và YAML chỉ đổi byte của đúng key đó: định dạng, thứ tự key và comment không liên quan giữ nguyên.
- **Rào chắn.** Đường dẫn ngoài root, `.git/`, file bí mật (`.env`, private key, config của agent), file nhị phân và hard link đều bị từ chối. Người ghi khóa theo inode: không khóa thì 40/40 lần chạy đồng thời mất một cập nhật; có khóa của batchx thì 0/40, người ghi thứ hai nhận xung đột để thử lại.
- **Hoàn tác.** Bật `journal: true` thì nhận `tx_id`; `batchx undo` chỉ đảo lại khi từ đó chưa có gì thay đổi.
- **Nhỏ với model.** Bề mặt MCP mặc định liệt kê ba tool trong khoảng 3,5 KB schema. `--surface edit` chỉ liệt kê `apply`, khoảng 1,5 KB.

## Vì sao dùng batchx?

Chọn batchx khi cần sửa chính xác trên nhiều file: nó gói request, kiểm cả lô trước khi ghi, và chỉ ra dòng có khả năng đúng khi một mốc đã lệch.

| Bạn cần gì | batchx | So với |
| --- | --- | --- |
| [Sửa 100 file Vite trong các thư mục chung](bench/README.md#grouped-replacements) | **ít hơn 31,8% đến 33,6% token request** và **thời gian CLI trung vị ít hơn 30,6% đến 38,7%** | Bản tốt nhất giữa Patchloom `tx` và `strict` ở từng chỉ số |
| [Từ chối mốc cũ, mơ hồ, trùng hoặc chồng nhau](bench/README.md#grouped-replacements) | **4/4 bị từ chối trước khi ghi** | 2/4 với Patchloom `strict`; 2/4 với template Python đã làm nóng; 0/4 với Patchloom `tx` |
| [Phục hồi khi gõ sai ở dòng thứ hai của mốc](bench/README.md#repair-hints-on-a-drifted-anchor) | Dòng gốc đứng đầu gợi ý trong **149/150** lần | 5/150 với Patchloom |

So với patchloom 0.37.11. Python đã làm nóng nhanh hơn ở bài sửa phẳng 100 file; dùng Patchloom khi cần sửa theo AST hoặc nhiều định dạng file hơn.

## Cài đặt

```sh
cargo install batchx            # Rust 1.88+
```

Hoặc binary dựng sẵn có checksum, không cần Rust. Linux và macOS (x86_64 và aarch64):

```sh
curl -fsSLO https://raw.githubusercontent.com/LuuKhoaHoc/batchx/main/install.sh
sh install.sh                   # tham số tùy chọn: vX.Y.Z; BATCHX_BIN_DIR thay cho ~/.local/bin
```

Script kiểm SHA-256 của gói và phiên bản của binary trước khi cài. Windows (x86_64) có gói `tar.gz` ở mỗi [release](https://github.com/LuuKhoaHoc/batchx/releases); đặt `batchx.exe` vào `PATH`. Việc sửa file nhắm tới workspace NTFS local trên Windows bản mới, và `verify` cần `sh` (ví dụ từ Git for Windows). Nếu agent không tìm thấy binary, thêm thư mục của nó vào `PATH` hoặc dùng đường dẫn đầy đủ.

## Nối agent của bạn

Một lệnh nối agent: mục MCP và quy tắc sửa file, đặt trong file của dự án hoặc, với `--global`, trong file cấp user.

```sh
batchx init --claude --codex --cursor --opencode --omp --zed --antigravity   # chọn tùy ý; --dry-run xem trước
```

MCP client nào khác dùng cùng server với mục này:

```json
{
  "mcpServers": {
    "batchx": {"command": "batchx", "args": ["mcp"]}
  }
}
```

Một mục global phục vụ mọi dự án: workspace lấy từ các root mà client chia sẻ, không có thì lấy thư mục nó khởi động server. `init` chạy lại an toàn, giữ comment và thiết lập riêng của bạn, và dừng trước khi ghi nếu có file không đọc được. Roots, `--surface`, `--allow-root` (Antigravity cần) và `--no-verify` có trong [tài liệu MCP](docs/reference.md#mcp-server-and-agent-wiring). Hãy để client vẫn hỏi duyệt trước khi ghi. Nên dùng MCP server thay vì CLI khi client hỗ trợ: trong bench vòng lặp agent, cùng các chỗ sửa tốn khoảng 1,2 lần token nếu đi qua CLI ([số đo](bench/README.md#agentic-loop-cli-vs-mcp-and-patchloom)).

## Benchmark

Chạy thật trên vite @ 814120f (2231 file được git theo dõi). Đối thủ: patchloom 0.37.11. Mỗi bài có fixture và bản build riêng, không phải một điểm tốc độ chung. Thời gian là trung vị đo trên máy; token request và output đếm bằng `o200k_base`. Không tính thời gian hay chi phí LLM.

| Bài | Kết quả đo |
| --- | --- |
| [Hậu tố chung và dòng chèn thêm](bench/README.md#shared-edits-each-against-patchloom-tx) | `each` với `below` dùng ít hơn 32,4% đến 48,2% token request và thời gian thực trung vị ít hơn 32,7% đến 43,4% ở bài hậu tố và chèn dòng. Mốc so: bản tốt nhất giữa Patchloom `tx` và `strict` ở từng chỉ số. |
| [Apply phẳng 100 file](bench/README.md#where-batchx-is-not-better-measured) | batchx 44,2 ms, Python đã làm nóng 27,3 ms. Patchloom `tx` mất 66,1 ms và `strict` 65,6 ms. Kích thước request phẳng: 7.111 so với 7.051 token của `tx`. |
| [Probe repo có giới hạn](bench/README.md#probe-git-status-ls-3-line-windows-3-searches-on-vite) | 25,9 ms và 3.766 token output, so với 66,8 ms và 3.747 của script Python khởi động lạnh. Một request gộp cho 8 lệnh gọi tool giả định, không chắc là ngần ấy lượt model. |
| [Trình kiểm rớt](bench/README.md#rollback-after-a-failed-verify-on_verify_fail) | batchx `keep` để lại 3 file đã đổi; `revert` để lại 0 trong 1 lệnh. Patchloom `tx` cộng `undo --apply` để lại 0 trong 2 lệnh. |
| [Sửa một key JSON](bench/README.md#json-edits-by-key) | batchx đúng 287/287, 1.343 dòng diff; Python đúng 287/287, 1.518 dòng diff; Patchloom `doc.set` đúng 285/287, 1.516 dòng diff. |
| [Vòng lặp agent với model](bench/README.md#agentic-loop-with-a-model) | `cx/gpt-6-luna` tìm và sửa code vite thật, batchx qua MCP so với `read_file` + `grep` + `str_replace`. Liệt kê cả năm tool: mỗi bên 92/96, 4,93 so với 3,94 lượt, 17,8k so với 3,6k token. [`--surface core`](bench/README.md#agentic-loop-after---surface-core) (mặc định mới): 90/96 so với 93/96, 3,65 so với 4,08 lượt, 5,5k so với 3,6k token. Mười hai chỗ sửa trong một `apply`: 2 lượt và 3,6k token so với 13 lượt và 20,2k. |

**Đánh đổi.** Ở các fixture này, Python đã làm nóng thắng về độ trễ apply. Phần token tiết kiệm nhờ gộp phụ thuộc vào việc đường dẫn lặp lại. Patchloom còn hỗ trợ sửa theo AST. [Kết quả có model trong vòng lặp](bench/README.md#model-in-the-loop) không cho thấy batchx chính xác hơn, và trong vòng lặp agent, batchx vẫn tốn nhiều token hơn read, grep và `str_replace` có sẵn khi sửa từng chỗ lẻ (x1,65 mỗi cặp ở `--surface core`); nó chỉ ít lượt và ít token hơn khi một `apply` thay cho nhiều lệnh gọi (12 chỗ sửa: 13 lượt còn 2).

**Ghi đồng thời:** mất cập nhật âm thầm ở 40/40 lần chạy gốc và 0/40 lần khi có khóa inode (mặc định và durable cộng lại), chạy lại trên 0.4.0 vẫn vậy. Khóa từ chối người ghi thứ hai chứ không trộn: cả 40 lần đồng thời đều báo xung đột để thử lại. [Cách tái hiện và kết quả theo chế độ](bench/README.md#concurrent-writers).

[Phương pháp, đối chứng và bảng đầy đủ](bench/README.md) · [Dữ liệu thô của bài gộp](bench/grouped/) · [Vòng sửa tiếp và outline](bench/README.md#fix-forward-loop-and-outline-no-model) · [Khảo sát cộng đồng](docs/plans/research/261213-1246-agent-batching.md)

## Khi nào không nên dùng batchx

- **Chỉ sửa một chỗ.** Đọc bằng tool có sẵn rồi `str_replace` rẻ hơn: batchx tốn khoảng 1,65 lần token cho mỗi cặp đọc và sửa ở `--surface core`. Nó đáng khi một `apply` thay cho nhiều lệnh gọi.
- **Refactor theo AST.** batchx so khớp văn bản, không phải cây cú pháp. Đổi tên symbol trên toàn dự án thì dùng công cụ refactor.
- **Cần độ trễ thấp nhất cho sửa phẳng.** Script Python đã làm nóng nhanh hơn ở bài 100 file (27,3 ms so với 44,2 ms). Ở đó batchx hơn ở phần kiểm tra, gợi ý và rollback.

## Tài liệu

Các tài liệu dưới đây viết bằng tiếng Anh, và bản README tiếng Anh là bản gốc: số liệu được cập nhật ở đó trước.

- [Tham chiếu](docs/reference.md): các dạng request, bề mặt MCP và roots, ngữ nghĩa `apply`, tùy chọn `probe`, exit code, giới hạn.
- [Benchmark](bench/README.md): phương pháp, đối chứng và bảng đầy đủ.
- `batchx schema apply|probe` in hợp đồng request dạng máy đọc được; `batchx example apply|probe` in mẫu.
- [TRIAL.md](TRIAL.md): nhật ký chỗ vướng, quyết định việc làm tiếp theo.

## Phát triển

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

## Liên kết

- Mã nguồn và release: <https://github.com/LuuKhoaHoc/batchx>
- Tên trên MCP Registry: `io.github.luukhoahoc/batchx`

## Giấy phép

MIT
