#![no_std] // don't link the Rust standard library
#![no_main] // disable the normal main entry point
 
use core::panic::PanicInfo;
 
// ---------------------------------------------------------------------------
// VGA text mode helpers (80x25 grid, 2 bytes per cell: character + color)
// Color byte = (background << 4) | foreground
// ---------------------------------------------------------------------------
 
const VGA: *mut u8 = 0xb8000 as *mut u8;
const WIDTH: usize = 80;
const HEIGHT: usize = 25;
 
// Code Page 437 characters (what VGA text mode actually uses)
const BOX_H: u8 = 0xCD; // ═
const BOX_V: u8 = 0xBA; // ║
const BOX_TL: u8 = 0xC9; // ╔
const BOX_TR: u8 = 0xBB; // ╗
const BOX_BL: u8 = 0xC8; // ╚
const BOX_BR: u8 = 0xBC; // ╝
const BLOCK_FULL: u8 = 0xDB; // █
const BLOCK_SHADE: u8 = 0xB0; // ░
 
/// Write one character with a color at (row, col). Out-of-range cells are ignored.
fn put(row: usize, col: usize, byte: u8, color: u8) {
    if row >= HEIGHT || col >= WIDTH {
        return;
    }
    let offset = (row * WIDTH + col) * 2;
    unsafe {
        VGA.add(offset).write_volatile(byte);
        VGA.add(offset + 1).write_volatile(color);
    }
}
 
/// Fill the whole screen with spaces in the given color.
fn clear(color: u8) {
    for row in 0..HEIGHT {
        for col in 0..WIDTH {
            put(row, col, b' ', color);
        }
    }
}
 
/// Print text starting at (row, col).
fn print_at(row: usize, col: usize, text: &[u8], color: u8) {
    for (i, &b) in text.iter().enumerate() {
        put(row, col + i, b, color);
    }
}
 
/// Print text centered horizontally on a row.
fn print_centered(row: usize, text: &[u8], color: u8) {
    let col = WIDTH.saturating_sub(text.len()) / 2;
    print_at(row, col, text, color);
}
 
/// Draw a double-line border around the whole screen.
fn draw_frame(color: u8) {
    for col in 1..WIDTH - 1 {
        put(0, col, BOX_H, color);
        put(HEIGHT - 1, col, BOX_H, color);
    }
    for row in 1..HEIGHT - 1 {
        put(row, 0, BOX_V, color);
        put(row, WIDTH - 1, BOX_V, color);
    }
    put(0, 0, BOX_TL, color);
    put(0, WIDTH - 1, BOX_TR, color);
    put(HEIGHT - 1, 0, BOX_BL, color);
    put(HEIGHT - 1, WIDTH - 1, BOX_BR, color);
}
 
/// Print a "[ OK ] message" line.
fn status(row: usize, text: &[u8]) {
    print_at(row, 20, b"[", 0x07);
    print_at(row, 21, b" OK ", 0x0A); // light green
    print_at(row, 25, b"]", 0x07);
    print_at(row, 27, text, 0x07);
}
 
/// Crude busy-wait delay. Adjust the number to make it faster or slower.
fn delay() {
    for _ in 0..1_000_000 {
        core::hint::spin_loop();
    }
}
 
/// Animated loading bar on the given row.
fn loading_bar(row: usize) {
    let col = 20;
    let width = 40;
 
    put(row, col, b'[', 0x07);
    put(row, col + width + 1, b']', 0x07);
 
    // empty bar first
    for i in 0..width {
        put(row, col + 1 + i, BLOCK_SHADE, 0x08); // dark gray
    }
    // then fill it up
    for i in 0..width {
        put(row, col + 1 + i, BLOCK_FULL, 0x0A); // light green
        delay();
    }
}
 
// ---------------------------------------------------------------------------
// ASCII art banner ("OS MINI"), 46 columns wide
// Raw byte strings (br"...") so backslashes don't need escaping.
// ---------------------------------------------------------------------------
 
static BANNER: [&[u8]; 5] = [
    br"  ___    ____      __  __   ___   _   _   ___ ",
    br" / _ \  / ___|    |  \/  | |_ _| | \ | | |_ _|",
    br"| | | | \___ \    | |\/| |  | |  |  \| |  | | ",
    br"| |_| |  ___) |   | |  | |  | |  | |\  |  | | ",
    br" \___/  |____/    |_|  |_| |___| |_| \_| |___|",
];
 
// One color per banner row (top to bottom gradient)
static BANNER_COLORS: [u8; 5] = [0x0F, 0x0B, 0x0B, 0x03, 0x03];
 
// ---------------------------------------------------------------------------
// Kernel entry point
// ---------------------------------------------------------------------------
 
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    clear(0x00); // black background
    draw_frame(0x09); // light blue border
 
    // banner
    for (i, line) in BANNER.iter().enumerate() {
        print_centered(3 + i, line, BANNER_COLORS[i]);
    }
 
    print_centered(9, b"A tiny operating system written in Rust", 0x0E);
 
    // fake boot log
    status(12, b"VGA text mode ready");
    status(13, b"Kernel entry point reached");
    status(14, b"Custom target: x86_64-blog_os");
 
    loading_bar(18);
 
    print_centered(21, b"Welcome to os_mini!", 0x0F);
 
    loop {}
}
 
// ---------------------------------------------------------------------------
// Panic handler: show a red banner instead of silently hanging
// ---------------------------------------------------------------------------
 
#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    print_centered(12, b" KERNEL PANIC ", 0x4F); // white on red
    loop {}
}