# Kodagen

Coding agent desktop sederhana (mirip Claude Code) yang memakai API key Anda sendiri.
Ditulis dengan Rust + egui: satu file executable (~16 MB), tanpa browser atau Node.js. Tampilan gelap modern dengan sidebar (folder kerja, riwayat, skill), bubble chat, blok kode dan diff berwarna.

## Fitur
- Chat dengan agent yang bisa memakai tools: `read_file`, `write_file`, `edit_file`, `list_dir`, `grep`, `glob`, `run_command`, `load_skill`, `task`. `grep` (regex isi file) dan `glob` (cari file) hanya membaca, menghormati `.gitignore`, dan tidak minta izin.
- **Project** di sidebar, seperti Claude Code: klik ikon **plus** di sebelah "PROJECT" untuk menambah folder, klik nama project (›) untuk membuka/menutup daftar sesinya, arahkan mouse ke project lalu ikon **plus** untuk sesi baru di folder itu atau ikon **x** untuk menghapusnya dari daftar (file tidak ikut terhapus). Daftar project dan status buka/tutupnya tersimpan. Agent hanya boleh menyentuh file di folder project, plus **folder tambahan** yang bisa ditambah per sesi lewat tombol **📁** di atas chat (seperti `/add-dir`).
- **Instruksi project**: isi `KODAGEN.md` (atau `AGENTS.md`, atau `CLAUDE.md`; yang pertama ada dipakai) di folder project otomatis masuk ke system prompt, begitu juga `~/.kodagen/KODAGEN.md` untuk semua project. Maksimal 20.000 karakter per file. Nama file yang dimuat tampil di baris status di bawah kotak input. Ketik `/init` supaya agent membuatkannya.
- **Slash command**: ketik `/` di kotak input untuk melihat daftar, **Tab** melengkapi.
  - `/help` daftar perintah · `/clear` percakapan baru di folder ini · `/compact [fokus]` ringkas riwayat dengan model supaya konteks lega · `/cost` token, konteks, dan biaya · `/model [nama]` lihat/ganti model · `/add-dir <folder>` tambah folder yang boleh diakses · `/init` buat `KODAGEN.md`.
  - **Perintah kustom**: `<project>/.kodagen/commands/<nama>.md` atau `~/.kodagen/commands/<nama>.md`. Isinya prompt, `$ARGUMENTS` diganti argumen yang diketik (front matter `description:` opsional). Contoh `fix.md`: `Perbaiki bug ini dan tambahkan tes: $ARGUMENTS`, dijalankan dengan `/fix login gagal`.
- **Token & biaya**: baris status menampilkan ukuran konteks saat ini (persen dari jendela konteks, jadi amber di 85%), total token masuk/keluar sesi, dan estimasi biaya. Isi harga per 1M token dan jendela konteks di ⚙ Pengaturan provider; tanpa harga, biaya tidak ditampilkan.
- **MCP** (Model Context Protocol): sambungkan server MCP supaya agent punya tool tambahan (filesystem, GitHub, database, browser, dll.). Buka lewat tombol **MCP** di sidebar atau `/mcp`: lihat status tiap server, aktifkan/nonaktifkan, tambah, hapus, atau **Muat ulang**.
  - Konfigurasi di `~/.kodagen/mcp.json` (global), `<project>/.kodagen/mcp.json`, atau `<project>/.mcp.json` (format Claude Code juga dibaca). Yang di project menang jika namanya sama:
    ```json
    {"mcpServers": {
      "files":  {"command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "."]},
      "remote": {"url": "https://example.com/mcp", "headers": {"Authorization": "Bearer ${MY_TOKEN}"}}
    }}
    ```
    `${VAR}` diganti variabel environment, jadi key tidak perlu ditulis di file.
  - Transport **stdio** (perintah dijalankan di folder project, harus ada di PATH; di macOS/Linux jalankan Kodagen dari terminal bila `npx` tidak ditemukan) dan **HTTP streamable**. Didukung: tools, resources (baca), dan prompts. Belum: sampling, roots, subscription.
  - Server dijalankan saat pesan pertama dikirim di project itu, dipakai bersama semua tab, dan berhenti saat aplikasi ditutup. Server yang gagal ditampilkan sebagai catatan di chat.
  - Tool tampil ke agent sebagai `mcp__<server>__<tool>`. Tool yang tidak ditandai `readOnlyHint` minta izin seperti perintah shell.
- **Mode Plan**: `/plan`, **Shift+Tab**, atau tombol *Plan* di bawah kotak input. Agent hanya punya tool baca (tanpa tulis file, shell, atau tool MCP yang tidak read-only), meneliti kode lalu menyusun rencana. Setelah rencana muncul, klik **Setujui & jalankan** (mode Plan mati, agent mulai bekerja) atau ketik revisi. Status tersimpan per sesi.
- **Aturan izin**: `.kodagen/permissions.json` (project) dan `~/.kodagen/permissions.json` (global): `{"allow": ["run_command:{cargo test,cargo test *}", "edit_file:src/**", "mcp__github__*"], "deny": ["run_command:rm -rf*"]}`. Aturan = `tool` atau `tool:pola` (glob; pola dicocokkan dengan perintah, path, atau argumen MCP). **deny selalu menang** (juga atas "Auto-setujui" dan di dalam perintah berantai); perintah berantai (`&&`, `;`, `|`), substitusi (`$(...)`) dan redirect (`>`) hanya lolos allow jika setiap bagiannya diizinkan dan tanpa substitusi/redirect. Tombol **Selalu izinkan** di kartu izin menyimpan aturan untuk jenis aksi itu. Kelola dengan `/permissions` (`allow <aturan>`, `deny <aturan>`, `rm <nomor>`).
- **Lampiran gambar**: tempel screenshot dengan **Ctrl+V**, seret-lepas file gambar ke jendela, atau klik ikon klip. Png/jpg/gif/webp, maks ~4,5 MB (screenshot besar diperkecil otomatis). Model harus mendukung vision. Menyeret file non-gambar dari dalam project menyisipkan `@path`.
- **Sebut file dengan `@`**: ketik `@src/ma…`, **Tab** (atau klik) melengkapi; isi file dilampirkan ke prompt saat dikirim (maks 60.000 karakter per file). Mengikuti `.gitignore`. Path dengan spasi belum didukung.
- **Prompt caching** (Anthropic): system prompt + tool dan pesan terbaru ditandai `cache_control`, jadi setiap langkah loop tool membaca konteks lama dari cache. Baris status menampilkan ⚡ persen masukan yang dibaca dari cache; `/cost` merinci, dan estimasi biaya memakai harga cache (baca 10%, tulis 125%).
- **Extended thinking**: `/think <token>` / `/think off`, atau kolom *Extended thinking* di Pengaturan provider (Anthropic, anggaran 1024–60000). Reasoning tampil sebagai blok "Berpikir" yang bisa dilipat. Server OpenAI-compatible yang mengirim `reasoning_content` juga ditampilkan. Jika model menolak `thinking: enabled`, set ke 0.
- **MCP resources & prompts**: resource server tersedia bagi agent lewat tool `mcp_list_resources` / `mcp_read_resource` (read-only, tanpa izin). Prompt server menjadi slash command `/mcp__<server>__<prompt> <argumen>` (argumen posisional; prompt dengan satu argumen menerima seluruh teks). Server baru terhubung setelah pesan pertama di project itu atau lewat `/mcp`, jadi perintahnya muncul setelah itu.
- **Tampilan**: ⚙ Pengaturan provider memuat tema **Gelap/Terang**, bahasa **Indonesia/English**, dan ukuran font/UI (slider, juga Ctrl +/−/0). Semua tersimpan.
- Konfirmasi sebelum menulis/mengedit file atau menjalankan perintah: **Izinkan**, **Izinkan semua (tugas ini)** (tidak bertanya lagi sampai agent selesai), atau **Tolak**. Bisa dimatikan permanen dengan "Auto-setujui".
- **Tombol Hentikan** (ikon stop) menggantikan tombol kirim saat agent bekerja: menghentikan jawaban yang sedang mengalir dan mematikan perintah shell beserta proses anaknya. Perintah shell juga otomatis dihentikan setelah 5 menit. Riwayat yang terlalu panjang dipangkas otomatis (hasil tool paling lama diganti catatan singkat) supaya tidak melewati batas konteks model.
- **Perintah shell dilipat**: `run_command` tampil sebagai satu baris kecil (ikon terminal + perintahnya) di chat. Klik untuk membuka perintah lengkap dan outputnya. Perintah yang gagal (exit bukan 0) diberi warna merah dan kode exit-nya.
- **Chat saja (tanpa project)**: klik ikon plus di bagian **CHAT SAJA** sidebar (atau ikon chat di jalur ikon saat sidebar diciutkan) untuk ngobrol biasa tanpa memilih folder. Mode ini tidak punya tool: agent tidak bisa membaca/menulis file atau menjalankan perintah, jadi tidak ada permintaan izin. Riwayatnya tersimpan seperti sesi lain dan tampil di grup CHAT SAJA. **Ctrl+T** membuat chat baru dengan mode yang sama dengan tab aktif.
- **Sidebar bisa diciutkan**: klik ikon sidebar di pojok kanan atas sidebar atau tekan **Ctrl+B**. Saat diciutkan, sidebar menjadi jalur ikon sempit (buka sidebar, chat baru, skill, pengaturan). Pilihan ini tersimpan. Ikon memakai font [Phosphor](https://phosphoricons.com), bukan emoji.
- **Tampilan diff**: setiap `write_file`/`edit_file` menampilkan baris yang dihapus (merah) dan ditambah (hijau), di kartu izin sebelum aksi dijalankan (tidak ditampilkan lagi di chat setelahnya).
- **Streaming**: jawaban muncul bertahap untuk semua provider.
- **Markdown dirender rapi**: heading, **bold**, `kode inline`, list, tabel, link, dan blok kode dengan syntax highlighting.
- **Skill & Agent** (tombol **Skill & Agent** (ikon puzzle)): lihat semua skill dan subagent, aktifkan/nonaktifkan, hapus, atau install baru. Ada dua lokasi, seperti di Claude Code:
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
- **Multi-sesi**: beberapa chat jalan bersamaan, masing-masing dengan agent, folder, dan statusnya sendiri. Sesi tampil di bawah project-nya: klik untuk pindah, ikon **x** untuk menutup (sesi yang sedang jalan tidak bisa ditutup). **Ctrl+T** chat baru di project yang sama, **Ctrl+1…9** pindah sesi. Sesi di background tetap jalan; ikonnya berputar saat bekerja dan jadi **!** kuning saat menunggu izin, ditambah tombol "🛡 N sesi menunggu izin" di atas. Permintaan izin tampil di atas kolom input (bukan pop-up), jadi sesi lain tetap bisa dibuka.
- **Auto-update**: saat dibuka, Kodagen mengecek rilis terbaru di GitHub (`awahids/kodagen`, ubah `REPO` di `src/update.rs`). Kalau ada versi lebih baru, muncul kartu **Versi baru** di sidebar: **Update sekarang** mengunduh binary untuk OS Anda, mengganti file aplikasi, lalu **Mulai ulang**. Cek manual dan opsi mematikannya ada di ⚙ Pengaturan.
- **Riwayat percakapan** tersimpan otomatis setelah setiap jawaban dan tampil (abu-abu) di bawah project-nya. Klik untuk melanjutkan, atau ikon tempat sampah untuk menghapus. Sesi dari folder yang bukan project lagi ada di grup **LAINNYA**.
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
1. Klik **Pengaturan provider** (ikon gear), isi API key untuk provider yang mau dipakai (ubah model jika perlu).
2. Pilih provider di dropdown, tambah folder proyek Anda lewat ikon **plus** di sebelah "PROJECT".
3. Ketik perintah, misalnya "buat script python hello world lalu jalankan", tekan **Ctrl+Enter**.
4. Setujui/tolak setiap aksi tulis file atau perintah shell yang diminta agent.

## Catatan
- Nama model default untuk OpenAI/Gemini/OpenRouter adalah tebakan terkini; ubah di kolom Model sesuai akun Anda.
- Perintah shell otomatis dihentikan setelah 5 menit.
- Riwayat disimpan sebagai file JSON di folder data aplikasi, subfolder `sessions/`.
- Di Linux, dialog folder memakai XDG desktop portal (sudah ada di GNOME/KDE dan desktop umum lainnya).
- Tes: `cargo test`
