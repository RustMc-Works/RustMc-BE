# RustMc

سرور ماینکرفت Bedrock (نسخهٔ 1.21.50) به زبان Rust.

## ساخت سرور

در Termux یا لینوکس:

```bash
curl -fsSL https://raw.githubusercontent.com/RustMc-Works/RustMc-BE/main/install.sh | bash
cd ~/RustMc && cargo run --release
```

فقط فایل‌های لازم برای اجرای سرور دانلود می‌شوند. اولین کامپایل طول می‌کشد.

حداکثر ۲۰ بازیکن (`RUSTMC_MAX_PLAYERS`)، حالت بازی با `RUSTMC_GAMEMODE`.

کتابخانه‌های `rm-libs` از [bedrock-rs](https://github.com/bedrock-crustaceans/bedrock-rs) (مجوز Apache-2.0) گرفته شده‌اند.
