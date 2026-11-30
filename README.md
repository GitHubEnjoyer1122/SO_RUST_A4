# os_mini

Kernel sistem operasi minimal yang ditulis dengan Rust, mengikuti tutorial [Writing an OS in Rust](https://os.phil-opp.com/) oleh Philipp Oppermann.

Kernel ini bisa dijalankan di QEMU dan menampilkan teks ke layar menggunakan VGA text buffer.

## Kebutuhan

- [Rust](https://rustup.rs/) yang diinstal lewat `rustup`
- [QEMU](https://www.qemu.org/download/) (perintah `qemu-system-x86_64` harus ada di PATH)
- Di Windows: Visual Studio Build Tools (workload "Desktop development with C++"), yang dibutuhkan Rust untuk proses linking tool host
- Git

## Cara Setup

### 1. Clone repository

```
git clone https://github.com/[GitHubEnjoyer1122/SISTEM_OPERASI_BERBASIS_RUST_KELOMPOK_A4.git](https://github.com/GitHubEnjoyer1122/SO_RUST_A4.git)
cd os_mini
```

### 2. Gunakan toolchain nightly

Project ini butuh Rust nightly karena memakai fitur yang belum stabil (`build-std`, custom target spec). Kalau repo ini punya file `rust-toolchain.toml`, rustup akan memilih nightly secara otomatis. Kalau tidak, jalankan:

```
rustup override set nightly
rustup component add rust-src
rustup component add llvm-tools-preview
```

Cek apakah sudah berhasil:

```
rustc --version
```

Outputnya harus mengandung kata `nightly`.

### 3. Install bootimage

```
cargo install bootimage
```

### 4. Build kernel

```
cargo build
```

Build pertama akan agak lama karena library `core` dikompilasi dari source.

### 5. Buat disk image yang bisa di-boot

```
cargo bootimage
```

Image akan dibuat di:

```
target/x86_64-blog_os/debug/bootimage-os_mini.bin
```

### 6. Jalankan di QEMU

```
cargo run
```

Atau jalankan QEMU secara manual:

```
qemu-system-x86_64 -drive format=raw,file=target/x86_64-blog_os/debug/bootimage-os_mini.bin
```

Jendela QEMU akan terbuka dan menampilkan output kernel.

## Struktur project

| Path | Fungsi |
| --- | --- |
| `src/main.rs` | Entry point kernel (`_start`) dan panic handler |
| `x86_64-blog_os.json` | Custom target specification untuk x86_64 bare metal |
| `.cargo/config.toml` | Pengaturan build: `build-std`, target default, runner QEMU |
| `Cargo.toml` | Dependency, termasuk crate `bootloader` |

## Troubleshooting

- **`-Z flag is only accepted on the nightly channel`**: kamu masih memakai Rust stable. Pindah ke nightly (langkah 2).
- **`.json target specs require -Zjson-target-spec`**: file `.cargo/config.toml` tidak ada atau tidak memiliki `json-target-spec = true` di bagian `[unstable]`.
- **`LNK1561: entry point must be defined`**: Cargo melakukan build untuk sistem host kamu. Pastikan `.cargo/config.toml` ada dan berisi `target = "x86_64-blog_os.json"`.
- **`Bootloader dependency not found`**: pastikan `bootloader = "0.9"` ada di bawah `[dependencies]` pada `Cargo.toml`.
- **`qemu-system-x86_64` tidak ditemukan**: install QEMU dan tambahkan foldernya ke PATH, lalu restart terminal.

## Catatan

- Pastikan folder `.cargo` ikut di-commit ke Git. Folder ini wajib ada agar build berhasil.
- Jangan commit folder `target/`. Tambahkan ke `.gitignore`:

```
/target
```
