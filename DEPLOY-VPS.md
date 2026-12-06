# Hướng dẫn đẩy code lên GitHub & Deploy lên VPS / Container Rust

## 1. Những file CẦN đẩy lên GitHub (tổng < 3 MB)

Chỉ đẩy mã nguồn sạch — **KHÔNG** đẩy binary `.exe` hay dữ liệu riêng tư:

- `src/` (toàn bộ mã nguồn Rust)
- `web/` (`index.html`, `items.json`, `items.pak`, `logo.jpg`, `avatar.jpg`)
- `patches/` (`azalea/`, `azalea-client/`, `azalea-core/` — **bắt buộc phải có** vì `Cargo.toml` trỏ vào đây)
- `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`
- `.github/workflows/build-linux.yml`
- `.gitignore`, `.env.example`, `start.sh`, `DEPLOY-VPS.md`

### Những file TUYỆT ĐỐI KHÔNG đẩy lên GitHub (đã chặn sẵn trong `.gitignore`)
- `auth-store.json` (chứa Discord Client Secret, session, danh sách key)
- `sync-config.json` (chứa token đồng bộ)
- `users/` (chứa tài khoản MC và cấu hình từng người dùng)
- `luckyvn-alpha-bot.exe` và `target/`
- `.env`

---

## 2. Lệnh đẩy lên GitHub (chạy trên Windows PowerShell)

```powershell
git init
git branch -M main
git add .
git status   # Kiem tra chac chan KHONG co auth-store.json, sync-config.json, users/, *.exe
git commit -m "LuckyVN Manager Rust + Global Sync"
git remote add origin https://github.com/<TEN_GITHUB>/<TEN_REPO>.git
git push -u origin main
```

---

## 3. Lấy file chạy Linux (QUAN TRỌNG cho gói App.Tiny 1 GB RAM / 5 GB Disk)

> **Lưu ý quan trọng:** Gói **App.Tiny (1 GB RAM, 5 GB ổ đĩa)** không đủ RAM/ổ đĩa để chạy `cargo build --release` trực tiếp trên container (sẽ bị OOM / lỗi 137).
> **Giải pháp chuẩn:** Để **GitHub Actions (miễn phí, 7 GB RAM)** tự build sẵn 1 file Linux duy nhất `luckyvn-alpha-bot` (~25–30 MB, đã nhúng toàn bộ giao diện `web/` bên trong), rồi chỉ việc chạy file đó trên container!
> Khi chạy thực tế, `luckyvn-alpha-bot` chỉ tốn ~40–60 MB RAM nền nên **App.Tiny 1 GB RAM** chạy mượt 15–25 acc MC 24/7, còn **App.Medium 2 GB RAM** chạy rất dư dả 40+ acc.

Sau khi `git push`:
1. Vào GitHub Repo → tab **Actions** → chọn workflow **Build Linux Binary (VPS / Pterodactyl)** (chạy khoảng 3–4 phút).
2. Tải file binary Linux `luckyvn-alpha-bot` từ mục **Artifacts** (`luckyvn-alpha-bot-linux`) hoặc mục **Releases → latest**.

---

## 4. Deploy lên Container Rust (Pterodactyl / App.Tiny / App.Medium)

1. Tạo server mới với phần mềm **Rust** (khuyên dùng **App.Tiny 7.000đ** cho 10–25 bot hoặc **App.Medium 15.000đ** nếu nhiều người dùng cùng chạy).
2. Vào **File Manager** trên panel:
   - Upload file `luckyvn-alpha-bot` (Linux binary đã tải từ GitHub) và file `start.sh` vào thư mục gốc `/home/container`.
   - (Tùy chọn) Upload thêm `sync-config.json` nếu bạn muốn web này đồng bộ Key & Discord chung với các web/máy khác.
3. Vào mục **Startup (Khởi chạy)**:
   - Nếu panel cho sửa **Startup Command**, đổi thành:
     ```bash
     chmod +x ./luckyvn-alpha-bot && ./luckyvn-alpha-bot
     ```
     *(hoặc `bash ./start.sh`)*
   - Kiểm tra **Port** được cấp (ví dụ `25xxx` hoặc `3000`). App tự đọc biến `SERVER_PORT` / `PORT` do panel cấp và lắng nghe trên `0.0.0.0`.
4. Bấm **Start** để khởi chạy web.
5. Vào **Discord Developer Portal → OAuth2 → Redirects**, thêm callback URL của VPS:
   ```text
   http://<IP_CONTAINER>:<PORT>/auth/discord/callback
   ```
   *(hoặc `https://<ten-mien-cua-ban>/auth/discord/callback` nếu gắn domain/Cloudflare)*.
6. Truy cập web → đăng nhập bằng tài khoản Discord `@realheung_` → vào **👑 Quản lý Key & Tài khoản**:
   - Tab **🌐 Chế độ Server**: chọn **Host / Tên miền riêng** và điền URL công khai của VPS.
   - Tab **🔗 Đồng bộ đa Web**: bật **GitHub Gist riêng** hoặc **Firebase** để quản lý toàn bộ Key & người dùng Discord của mọi IP và mọi Web tại một chỗ.
