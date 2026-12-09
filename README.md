# Kodagen

Coding agent desktop sederhana (mirip Claude Code) yang memakai API key Anda sendiri.
Ditulis dengan Rust + egui: satu file executable (~16 MB), tanpa browser atau Node.js. Tampilan gelap modern dengan sidebar (folder kerja, riwayat, skill), bubble chat, blok kode dan diff berwarna.

## Fitur
- Chat dengan agent yang bisa memakai tools: `read_file`, `write_file`, `edit_file`, `list_dir`, `run_command`, `load_skill`, `task`.
- **Project** di sidebar, seperti Claude Code: klik **＋** di sebelah "PROJECT" untuk menambah folder, klik nama project (›) untuk membuka/menutup daftar sesinya, arahkan mouse ke project lalu **＋** untuk sesi baru di folder itu atau **✕** untuk menghapusnya dari daftar (file tidak ikut terhapus). Daftar project dan status buka/tutupnya tersimpan. Agent hanya boleh menyentuh file di folder project, plus **folder tambahan** yang bisa ditambah per sesi lewat tombol **📁** di atas chat (seperti `/add-dir`).
- Konfirmasi sebelum menulis/mengedit file atau menjalankan perintah: **Izinkan**, **Izinkan semua (tugas ini)** (tidak bertanya lagi sampai agent selesai), atau **Tolak**. Bisa dimatikan permanen dengan "Auto-setujui".
- **Tampilan diff**: setiap `write_file`/`edit_file` menampilkan baris yang dihapus (merah) dan ditambah (hijau), di dialog izin dan di log chat.
- **Streaming**: jawaban muncul bertahap untuk semua provider.
- **Markdown dirender rapi**: heading, **bold**, `kode inline`, list, tabel, link, dan blok kode dengan syntax highlighting.
- **Skill & Agent** (tombol **🧩 Skill & Agent**): lihat semua skill dan subagent, aktifkan/nonaktifkan, hapus, atau install baru. Ada dua lokasi, seperti di Claude Code:
  - **Global** `~/.kodagen/` berlaku untuk semua project
  - **Project** `<folder kerja>/.kodagen/` hanya untuk project itu (menang jika namanya sama dengan yang global)
- **Install** dari: `owner/repo` GitHub, link `https://github.com/owner/repo/tree/main/path`, URL git apa saja, atau folder lokal. Semua folder berisi `SKILL.md` dipasang sebagai skill, dan file `*.md` di folder `agents/` dipasang sebagai subagent. Perlu Git terinstall untuk sumber git. Install ulang = update.
- **Skill**: `<lokasi>/skills/<nama>/SKILL.md`. Nama dan deskripsi (front matter `name:` / `description:`) masuk ke system prompt, lalu agent memuat isi lengkapnya dengan tool `load_skill` saat dibutuhkan. Contoh:
  ```
  ---
  name: gaya-python
  description: Aturan gaya kode Python di project ini
  ---
  Pakai docstring di setiap fungsi dan f-string untuk format teks.
  ```
- **Subagent**: tool `task` menjalankan agent baru dengan konteks terpisah untuk sub-tugas (provider/model sama), lalu hanya jawaban akhirnya yang dikembalikan ke agent utama. Aksinya tampil dengan tanda `↳` dan tetap minta izin. Subagent tidak bisa membuat subagent lagi.
- **Subagent kustom**: `<lokasi>/agents/<nama>.md` dengan front matter `name:` + `description:`; isinya jadi instruksi tambahan subagent itu. Agent utama memilihnya lewat field `agent` di tool `task`. Contoh:
  ```
  ---
  name: reviewer
  description: Review kode dan cari bug, tanpa mengubah file
  ---
  Kamu reviewer kode. Jangan menulis atau mengedit file. Laporkan temuan dengan path:baris.
  ```
- **Multi-sesi**: beberapa chat jalan bersamaan, masing-masing dengan agent, folder, dan statusnya sendiri. Sesi tampil di bawah project-nya: klik untuk pindah, **✕** untuk menutup (sesi yang sedang jalan tidak bisa ditutup). **Ctrl+T** chat baru di project yang sama, **Ctrl+1…9** pindah sesi. Sesi di background tetap jalan; ikonnya berputar saat bekerja dan jadi **!** kuning saat menunggu izin, ditambah tombol "🛡 N sesi menunggu izin" di atas. Permintaan izin tampil di atas kolom input (bukan pop-up), jadi sesi lain tetap bisa dibuka.
- **Auto-update**: saat dibuka, Kodagen mengecek rilis terbaru di GitHub (`awahids/kodagen`, ubah `REPO` di `src/update.rs`). Kalau ada versi lebih baru, muncul kartu **⬆ Versi baru** di sidebar: **Update sekarang** mengunduh binary untuk OS Anda, mengganti file aplikasi, lalu **Mulai ulang**. Cek manual dan opsi mematikannya ada di ⚙ Pengaturan.
- **Riwayat percakapan** tersimpan otomatis setelah setiap jawaban dan tampil (abu-abu) di bawah project-nya. Klik untuk melanjutkan, atau 🗑 untuk menghapus. Sesi dari folder yang bukan project lagi ada di grup **LAINNYA**.
- Multi-provider, pilih dari dropdown:
  - **Anthropic** (Messages API) — default `claude-opus-5-5`
  - **OpenAI**, **Gemini** (endpoint OpenAI-compatible), **OpenRouter**
  - **Custom**: server OpenAI-compatible apa saja (Ollama, LM Studio, Groq, DeepSeek, dll.) — ganti Base URL
- API key, model, dan folder tersimpan otomatis di folder data aplikasi (teks biasa, hanya di komputer Anda).

## Install (otomatis)
Ekstrak arsip, lalu dari folder `kodagen`:

- **macOS / Linux**: `./install.sh`
- **Windows** (PowerShell): `powershell -ExecutionPolicy Bypass -File install.ps1`

Script akan:
1. Menginstall Rust lewat rustup kalau `cargo` belum ada.
2. Menyiapkan compiler yang dibutuhkan: Xcode Command Line Tools (macOS), `build-essential`/gcc dan library window (Linux, lewat apt/dnf/pacman/zypper, mungkin minta password sudo), atau Visual Studio C++ Build Tools lewat winget (Windows).
3. Build mode release dan memasang `kodagen` ke `~/.cargo/bin` (sudah ada di PATH setelah rustup).
4. Membuat shortcut: menu aplikasi (Linux), `~/Applications/Kodagen.app` (macOS), Start Menu + Desktop (Windows).

Jalankan script yang sama lagi untuk update setelah mengganti source.

## Merilis versi baru (untuk auto-update)
1. Buat repo GitHub `awahids/kodagen` (publik, agar aplikasi bisa membaca rilis tanpa token) dan push source ini.
2. Naikkan `version` di `Cargo.toml` (mis. `0.3.0`), commit, lalu buat tag yang sama: `git tag v0.3.0 && git push --tags`.
3. GitHub Actions (`.github/workflows/release.yml`) build untuk macOS (Apple Silicon + Intel), Linux, dan Windows, lalu memasang binary-nya di halaman Release. Aplikasi yang sudah terpasang akan menawarkan update saat dibuka berikutnya.

Binary dari Actions tidak ditandatangani. Update dari dalam aplikasi tidak kena peringatan Gatekeeper/SmartScreen karena file diunduh langsung oleh Kodagen, tapi unduhan manual lewat browser bisa kena.

## Build manual
1. Install Rust: https://rustup.rs
2. Linux saja, install library sistem (Debian/Ubuntu):
   `sudo apt install build-essential libxkbcommon-x11-0 libgl1`
3. Di folder ini: `cargo run --release`. Hasil build ada di `target/release/kodagen` (`kodagen.exe` di Windows).

## Pemakaian
1. Klik **⚙ Pengaturan**, isi API key untuk provider yang mau dipakai (ubah model jika perlu).
2. Pilih provider di dropdown, tambah folder proyek Anda lewat **＋** di sebelah "PROJECT".
3. Ketik perintah, misalnya "buat script python hello world lalu jalankan", tekan **Ctrl+Enter**.
4. Setujui/tolak setiap aksi tulis file atau perintah shell yang diminta agent.

## Catatan
- Nama model default untuk OpenAI/Gemini/OpenRouter adalah tebakan terkini; ubah di kolom Model sesuai akun Anda.
- Perintah shell tidak punya timeout.
- Riwayat disimpan sebagai file JSON di folder data aplikasi, subfolder `sessions/`.
- Di Linux, dialog folder memakai XDG desktop portal (sudah ada di GNOME/KDE dan desktop umum lainnya).
- Tes: `cargo test`
