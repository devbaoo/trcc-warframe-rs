# TRCC Warframe RS (`trcc-warframe-rs`)

Bản thay thế **viết bằng Rust siêu nhẹ** cho phần mềm điều khiển màn hình LCD tản nhiệt **Thermalright** (`VID 0416 : PID 5302`, màn hình `320×240` RGB565 như **Frozen Warframe SE**, Frozen Warframe, BA120 Vision...).

> **Tại sao nên dùng?** Bản TRCC Python/Qt6 mặc định chạy tới **3 tiến trình**, ngốn **~537 MB RAM thực (~1.91 GB Private Commit)**. Bản Rust này gộp tất cả thành **1 file `.exe` ~1.5 MB**, chỉ tốn **~40 MB RAM thực (~28 MB Private Commit)** — nhẹ hơn **13×–67×**!

| Chỉ số (đo thực tế trên Windows 11) | TRCC Python/Qt6 | `trcc-warframe-rs` (Rust) | Mức giảm |
|---|---:|---:|---:|
| Số tiến trình | 3 | **1** | -67% |
| RAM thực (Working Set) | 536.8 MB | **~40 MB** *(gồm cả `nvml.dll`)* | **-92.5%** |
| Private Commit Memory | 1,908.7 MB | **~28 MB** | **-98.5%** |
| Dung lượng gói cài | ~400+ MB | **~1.7 MB** | **~230× nhẹ hơn** |

---

## Tính năng đầy đủ
* **Chạy ngầm System Tray + Web Control Panel (`http://127.0.0.1:18420`):** không tốn RAM nuôi cửa sổ Qt6/Electron khi đóng; click đúp icon khay hệ thống để mở giao diện điều khiển bất cứ lúc nào.
* **Hỗ trợ mọi định dạng Media:**
  * Ảnh tĩnh: `PNG`, `JPG`, `BMP`, `WebP`
  * Ảnh động: `GIF`
  * Video: `MP4`, `WebM`, `MKV`, `MOV`, `AVI` *(stream trực tiếp qua pipe `ffmpeg.exe` vào đúng 1 buffer `230 KB`, không bung hàng trăm ảnh `.bmp`)*
  * Thư mục Theme TRCC có sẵn (`theme320240/Theme1`… kèm lớp mask `01.png`)
* **Kéo thả & Tải file trực tiếp trên trình duyệt** + **Thư viện nhanh** đổi hình/theme trong 1 click.
* **4 kiểu Overlay thông số sắc nét:** `Dashboard`, `Minimal`, `Cyber`, `Off` (chỉnh độ sáng 5–100%, xoay 0°/90°/180°/270°, FPS 10–30).
* **Đọc cảm biến phần cứng thời gian thực:**
  * **GPU NVIDIA** (`nvml.dll`, không cần Admin): nhiệt độ, % tải, VRAM, xung nhịp.
  * **CPU & RAM** (`sysinfo`, không cần Admin): % tải CPU, xung nhịp, dung lượng RAM.
  * **Nhiệt độ & công suất gói CPU Intel:** đọc qua **PawnIO** (khi chạy quyền Administrator) hoặc **HWiNFO64 Shared Memory** (không cần Admin).

---

## Hướng dẫn sử dụng nhanh (Không cần cài Rust)

1. Vào mục [**Releases**](../../releases/latest) và tải file **`trcc-warframe-rs-v0.2.0-windows-x64.zip`**.
2. **Giải nén** ra một thư mục cố định (ví dụ `C:\Tools\trcc-warframe-rs\`).
3. Nháy đúp **`Start-TRCC-Rust.bat`**:
   * Tự động tắt bản TRCC cũ (nếu đang chạy) để nhường cổng USB WinUSB.
   * Chạy ngầm ở **System Tray** và tự mở trang điều khiển **`http://127.0.0.1:18420`**.
4. *(Tùy chọn)* Nháy đúp **`Install-Autostart.bat`** để tự khởi động cùng Windows (nhớ tắt Autostart của TRCC cũ để tránh xung đột USB).

### Lưu ý nhỏ
* **Driver WinUSB:** Máy đã từng cài TRCC hoặc cài driver WinUSB cho thiết bị `0416:5302` (`MI_01`) sẽ chạy ngay lập tức.
* **Chạy Video MP4/WebM:** Ảnh tĩnh và GIF chạy sẵn không cần gì thêm. Nếu muốn phát video MP4/WebM, chỉ cần đặt file `ffmpeg.exe` cùng thư mục với `trcc-warframe-rs.exe` (hoặc cài `ffmpeg` trên `PATH` / giữ nguyên `C:\Program Files\TRCC\ffmpeg.exe`).
* **Đọc nhiệt độ CPU Intel:**
  * Cách 1: Chạy **`Start-TRCC-Rust-Admin.bat`** (nếu máy đã cài driver [PawnIO](https://pawnio.eu)).
  * Cách 2: Bật **HWiNFO64** với tùy chọn *Shared Memory Support* (không cần chạy app quyền Admin).

---

## Tùy chọn dòng lệnh (CLI)
```powershell
# Chạy ngầm mặc định (Tray + Web UI :18420)
.\trcc-warframe-rs.exe

# Gửi 1 frame test rồi thoát
.\trcc-warframe-rs.exe --once --overlay dashboard

# Chạy không cần System Tray với media & cấu hình riêng
.\trcc-warframe-rs.exe --headless --media "C:\path\to\clip.mp4" --overlay minimal --brightness 80
```
File cấu hình được tự động lưu tại `%APPDATA%\trcc-warframe-rs\config.toml`.

---

## Tự build từ mã nguồn (Build from Source)
```powershell
git clone https://github.com/devbaoo/trcc-warframe-rs.git
cd trcc-warframe-rs
cargo build --release
```
Copy `libusb-1.0.dll` vào cạnh `target\release\trcc-warframe-rs.exe` rồi chạy `Start-TRCC-Rust.bat`.

---

## Tham khảo & Giấy phép
* Đặc tả giao thức USB Type-2 (`0416:5302`, `PM=58`) tham khảo từ dự án mã nguồn mở [Lexonight1/thermalright-trcc-linux](https://github.com/Lexonight1/thermalright-trcc-linux) và được kiểm chứng khớp byte-identical 1,236/1,236 case bằng [erkamyaman/rust-anything](https://github.com/erkamyaman/rust-anything).
* Mã nguồn phát hành theo giấy phép **MIT** ([LICENSE](LICENSE)). Gói phát hành Windows đính kèm `libusb-1.0.dll` (LGPL-2.1).
