#![no_std] // don't link the Rust standard library
#![no_main] // disable the normal main entry point

use core::arch::{asm, global_asm};
use core::cell::UnsafeCell;
use core::fmt::{self, Write};
use core::panic::PanicInfo;

// ===========================================================================
// PART 0: small helpers
// ===========================================================================

/// A "global variable box". Rust refuses to let you change a plain `static`,
/// so we wrap the value in this box. This is only safe because we make sure
/// that the timer interrupt cannot fire while kernel data is being changed
/// (see `without_interrupts` below).
struct Global<T>(UnsafeCell<T>);
unsafe impl<T> Sync for Global<T> {}

impl<T> Global<T> {
    const fn new(value: T) -> Self {
        Global(UnsafeCell::new(value))
    }
    /// Never keep the returned reference alive across a thread switch.
    #[allow(clippy::mut_from_ref)]
    fn get(&self) -> &mut T {
        unsafe { &mut *self.0.get() }
    }
}

/// Read one byte from a hardware "port" (a numbered mailbox on the hardware).
fn inb(port: u16) -> u8 {
    let value: u8;
    unsafe {
        asm!("in al, dx", in("dx") port, out("al") value,
             options(nomem, nostack, preserves_flags));
    }
    value
}

/// Write one byte to a hardware port.
fn outb(port: u16, value: u8) {
    unsafe {
        asm!("out dx, al", in("dx") port, in("al") value,
             options(nomem, nostack, preserves_flags));
    }
}

/// A tiny pause some old hardware needs between two port writes.
fn io_wait() {
    outb(0x80, 0);
}

/// Write a 16-bit value to an I/O port (outb writes 8 bits, this writes 16).
fn outw(port: u16, value: u16) {
    unsafe {
        asm!("out dx, ax", in("dx") port, in("ax") value,
             options(nomem, nostack, preserves_flags));
    }
}

/// Write a 16-bit value to an I/O port (outb writes 8 bits, this writes 16).
fn outw(port: u16, value: u16) {
    unsafe {
        asm!("out dx, ax", in("dx") port, in("ax") value,
             options(nomem, nostack, preserves_flags));
    }
}

/// Stop the CPU until the next interrupt arrives (saves power, never spins).
fn halt() {
    unsafe { asm!("hlt", options(nomem, nostack)) };
}

fn interrupts_enabled() -> bool {
    let flags: u64;
    unsafe { asm!("pushfq", "pop {}", out(reg) flags, options(preserves_flags)) };
    flags & (1 << 9) != 0 // bit 9 of the CPU flags = "interrupts allowed"
}

/// Run `f` with the timer switched off, so that no thread switch can happen in
/// the middle. Think of it as `lock; do the work; unlock` around shared data.
/// (cli = "clear interrupt flag", sti = "set interrupt flag")
fn without_interrupts<R>(f: impl FnOnce() -> R) -> R {
    let was_on = interrupts_enabled();
    unsafe { asm!("cli", options(nostack)) };
    let result = f();
    if was_on {
        unsafe { asm!("sti", options(nostack)) };
    }
    result
}

// ===========================================================================
// PART 1: screen (VGA text mode, 80x25 cells, 2 bytes per cell)
// ===========================================================================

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

/// Read back what is stored at (row, col). Needed to scroll the screen.
fn get(row: usize, col: usize) -> (u8, u8) {
    let offset = (row * WIDTH + col) * 2;
    unsafe { (VGA.add(offset).read_volatile(), VGA.add(offset + 1).read_volatile()) }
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

// ---------------------------------------------------------------------------
// A console with a cursor (like a terminal) + print!/println! macros
// ---------------------------------------------------------------------------

// Scrollback: the screen only has 25 rows, so every line that scrolls off the
// top is saved here. PgUp/PgDn let the user look at it again (like a terminal).
const HIST_LINES: usize = 300; // how many old lines we remember
const VIEW_ROWS: usize = HEIGHT - 1; // while scrolling, the last row is a status bar

struct Console {
    row: usize,
    col: usize,
    color: u8,
    hist: [[u16; WIDTH]; HIST_LINES], // old lines, a ring buffer (char | color << 8)
    hist_len: usize,                  // how many lines are stored
    hist_head: usize,                 // where the next old line is written
    view: usize,                      // 0 = normal, N = looking N lines back
    live: [u16; WIDTH * HEIGHT],      // copy of the normal screen while looking back
}

/// A tiny text buffer so we can format the status bar without an allocator.
struct LineBuf {
    b: [u8; WIDTH],
    n: usize,
}

impl fmt::Write for LineBuf {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &x in s.as_bytes() {
            if self.n < WIDTH {
                self.b[self.n] = x;
                self.n += 1;
            }
        }
        Ok(())
    }
}

impl Console {
    const fn new() -> Self {
        Console {
            row: 0,
            col: 0,
            color: 0x07, // light gray on black
            hist: [[0; WIDTH]; HIST_LINES],
            hist_len: 0,
            hist_head: 0,
            view: 0,
            live: [0; WIDTH * HEIGHT],
        }
    }

    fn write_byte(&mut self, byte: u8) {
        self.leave_view(); // new output always brings us back to the normal screen
        match byte {
            b'\n' => self.new_line(),
            8 => self.backspace(),
            0x20..=0x7e => self.put_char(byte), // normal printable ASCII
            _ => self.put_char(0xfe),           // anything else shows as a block
        }
    }

    fn put_char(&mut self, byte: u8) {
        if self.col >= WIDTH {
            self.new_line(); // line is full: wrap
        }
        put(self.row, self.col, byte, self.color);
        self.col += 1;
    }

    fn backspace(&mut self) {
        if self.col > 0 {
            self.col -= 1;
            put(self.row, self.col, b' ', self.color);
        }
    }

    fn new_line(&mut self) {
        self.col = 0;
        if self.row + 1 < HEIGHT {
            self.row += 1;
        } else {
            self.scroll();
        }
    }

    /// Move every line up by one and blank the last line.
    fn scroll(&mut self) {
        self.push_history(); // remember the line that is about to disappear
        for row in 1..HEIGHT {
            for col in 0..WIDTH {
                let (ch, attr) = get(row, col);
                put(row - 1, col, ch, attr);
            }
        }
        for col in 0..WIDTH {
            put(HEIGHT - 1, col, b' ', self.color);
        }
    }

    /// Save the top screen row into the history ring buffer.
    fn push_history(&mut self) {
        let mut line = [0u16; WIDTH];
        for col in 0..WIDTH {
            let (ch, attr) = get(0, col);
            line[col] = ch as u16 | ((attr as u16) << 8);
        }
        self.hist[self.hist_head] = line;
        self.hist_head = (self.hist_head + 1) % HIST_LINES;
        if self.hist_len < HIST_LINES {
            self.hist_len += 1;
        }
    }

    /// Line number `v` of "history followed by the normal screen" (0 = oldest).
    fn virtual_line(&self, v: usize) -> [u16; WIDTH] {
        if v < self.hist_len {
            self.hist[(self.hist_head + HIST_LINES - self.hist_len + v) % HIST_LINES]
        } else {
            let r = v - self.hist_len;
            let mut out = [0u16; WIDTH];
            out.copy_from_slice(&self.live[r * WIDTH..(r + 1) * WIDTH]);
            out
        }
    }

    /// Draw the window that is `self.view` lines back, plus the status bar.
    fn render_view(&mut self) {
        let total = self.hist_len + HEIGHT;
        let start = total - self.view - VIEW_ROWS;
        for r in 0..VIEW_ROWS {
            let line = self.virtual_line(start + r);
            for c in 0..WIDTH {
                put(r, c, line[c] as u8, (line[c] >> 8) as u8);
            }
        }
        let mut bar = LineBuf { b: [b' '; WIDTH], n: 0 };
        let _ = fmt::Write::write_fmt(
            &mut bar,
            format_args!(
                " SCROLLBACK: lines {}-{} of {} | PgUp/PgDn/Up/Down = scroll | End = back to prompt",
                start + 1,
                start + VIEW_ROWS,
                total
            ),
        );
        for c in 0..WIDTH {
            put(HEIGHT - 1, c, bar.b[c], 0x70); // black on light gray
        }
        let hidden = (HEIGHT * WIDTH) as u16; // a cursor position off the screen = hidden
        outb(0x3D4, 0x0F);
        outb(0x3D5, (hidden & 0xFF) as u8);
        outb(0x3D4, 0x0E);
        outb(0x3D5, (hidden >> 8) as u8);
    }

    /// Look further back (up = true) or come forward again (up = false).
    fn scroll_view(&mut self, up: bool, amount: usize) {
        if up {
            if self.hist_len == 0 {
                return; // nothing has scrolled off yet
            }
            if self.view == 0 {
                for row in 0..HEIGHT {
                    for col in 0..WIDTH {
                        let (ch, attr) = get(row, col);
                        self.live[row * WIDTH + col] = ch as u16 | ((attr as u16) << 8);
                    }
                }
            }
            self.view = (self.view + amount).min(self.hist_len + 1);
            self.render_view();
        } else {
            if self.view == 0 {
                return;
            }
            self.view = self.view.saturating_sub(amount);
            if self.view == 0 {
                self.restore_live();
            } else {
                self.render_view();
            }
        }
    }

    /// Put the normal screen back (after looking at the history).
    fn restore_live(&mut self) {
        for row in 0..HEIGHT {
            for col in 0..WIDTH {
                let v = self.live[row * WIDTH + col];
                put(row, col, v as u8, (v >> 8) as u8);
            }
        }
        self.view = 0;
        self.update_cursor();
    }

    fn leave_view(&mut self) {
        if self.view > 0 {
            self.restore_live();
        }
    }

    /// Move the blinking hardware cursor to where the next character goes.
    fn update_cursor(&self) {
        let col = if self.col >= WIDTH { WIDTH - 1 } else { self.col };
        let pos = (self.row * WIDTH + col) as u16;
        outb(0x3D4, 0x0F); // "low byte of the cursor position follows"
        outb(0x3D5, (pos & 0xFF) as u8);
        outb(0x3D4, 0x0E); // "high byte follows"
        outb(0x3D5, (pos >> 8) as u8);
    }
}

// Implementing this trait is what lets `format_args!("{}", 5)` write into it.
impl fmt::Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            self.write_byte(byte);
        }
        self.update_cursor();
        Ok(())
    }
}

static CONSOLE: Global<Console> = Global::new(Console::new());

// Every function below that touches CONSOLE switches the timer off first.
// Otherwise a thread switch in the middle of a print would garble the screen.

fn _print(args: fmt::Arguments) {
    without_interrupts(|| {
        let _ = CONSOLE.get().write_fmt(args);
    });
}

/// Print with a temporary color, then go back to the old color.
fn _print_color(color: u8, args: fmt::Arguments) {
    without_interrupts(|| {
        let c = CONSOLE.get();
        let old = c.color;
        c.color = color;
        let _ = c.write_fmt(args);
        c.color = old;
    });
}

/// Change the color used by the next print!/println! (same color byte as before).
fn set_color(color: u8) {
    without_interrupts(|| CONSOLE.get().color = color);
}

/// Print one raw byte (also CP437 characters such as box and block symbols).
fn print_raw(byte: u8) {
    without_interrupts(|| {
        let c = CONSOLE.get();
        c.write_byte(byte);
        c.update_cursor();
    });
}

/// Scroll the history view (called by the keyboard code for PgUp/PgDn/...).
fn scroll_view(up: bool, amount: usize) {
    without_interrupts(|| CONSOLE.get().scroll_view(up, amount));
}

/// Wipe the screen and put the cursor back at the top-left corner.
fn clear_console() {
    without_interrupts(|| {
        let c = CONSOLE.get();
        c.view = 0; // we wipe the screen anyway, no need to restore it
        c.hist_len = 0; // a cleared screen also forgets the old lines
        c.hist_head = 0;
        clear(0x07);
        c.row = 0;
        c.col = 0;
        c.update_cursor();
    });
}

macro_rules! print {
    ($($arg:tt)*) => (_print(format_args!($($arg)*)));
}

macro_rules! println {
    () => (print!("\n"));
    ($($arg:tt)*) => (print!("{}\n", format_args!($($arg)*)));
}

/// println with a color: cprintln!(0x0B, "hello {}", 5);
macro_rules! cprintln {
    ($color:expr, $($arg:tt)*) => (
        _print_color($color, format_args!("{}\n", format_args!($($arg)*)))
    );
}

// ===========================================================================
// PART 2: keyboard (PS/2, polling = keep asking "any key yet?")
// ===========================================================================
// The keyboard does not send letters. It sends "scancodes": a number when a
// key goes DOWN, and the same number + 0x80 when the key comes back UP.

const KBD_DATA: u16 = 0x60; // the byte from the keyboard shows up here
const KBD_STATUS: u16 = 0x64; // "is a byte waiting?" is answered here

struct Keyboard {
    shift: bool,    // is a Shift key currently held down?
    extended: bool, // did we just see the 0xE0 "special key follows" prefix?
}

static KEYBOARD: Global<Keyboard> = Global::new(Keyboard { shift: false, extended: false });

fn read_scancode() -> Option<u8> {
    let status = inb(KBD_STATUS);
    if status & 0x01 == 0 {
        return None; // bit 0 = 0: nothing waiting
    }
    let byte = inb(KBD_DATA);
    if status & 0x20 != 0 {
        return None; // bit 5 = 1: that byte came from a mouse, ignore it
    }
    Some(byte)
}

/// Check the keyboard once. Gives back a character if a key was just pressed.
/// Special values: b'\n' = Enter, 8 = Backspace.
fn poll_char() -> Option<u8> {
    let code = read_scancode()?;
    let kb = KEYBOARD.get();

    if code == 0xE0 {
        kb.extended = true; // arrow keys etc.: skip the byte that follows
        return None;
    }
    if kb.extended {
        kb.extended = false;
        if code & 0x80 == 0 {
            // special keys: look through the lines that scrolled off the screen
            match code {
                0x49 => scroll_view(true, 20),  // Page Up
                0x51 => scroll_view(false, 20), // Page Down
                0x48 => scroll_view(true, 1),   // Up arrow
                0x50 => scroll_view(false, 1),  // Down arrow
                0x47 => scroll_view(true, 100_000), // Home: oldest line
                0x4F => scroll_view(false, 100_000), // End: back to the prompt
                _ => {}
            }
        }
        return None;
    }

    let released = code & 0x80 != 0;
    let key = code & 0x7F;

    match key {
        0x2A | 0x36 => {
            kb.shift = !released; // left / right Shift
            None
        }
        0x1C if !released => Some(b'\n'), // Enter
        0x0E if !released => Some(8),     // Backspace
        _ if released => None,            // ignore "key up" events
        _ => decode(key, kb.shift),
    }
}

/// Loop until a key is pressed, then return it.
fn read_char() -> u8 {
    loop {
        if let Some(c) = poll_char() {
            return c;
        }
        core::hint::spin_loop();
    }
}

/// Scancode -> (normal character, character when Shift is held). US layout.
/// Think of it as one big `switch` statement.
fn decode(key: u8, shift: bool) -> Option<u8> {
    let (normal, shifted) = match key {
        0x02 => (b'1', b'!'),
        0x03 => (b'2', b'@'),
        0x04 => (b'3', b'#'),
        0x05 => (b'4', b'$'),
        0x06 => (b'5', b'%'),
        0x07 => (b'6', b'^'),
        0x08 => (b'7', b'&'),
        0x09 => (b'8', b'*'),
        0x0A => (b'9', b'('),
        0x0B => (b'0', b')'),
        0x0C => (b'-', b'_'),
        0x0D => (b'=', b'+'),
        0x10 => (b'q', b'Q'),
        0x11 => (b'w', b'W'),
        0x12 => (b'e', b'E'),
        0x13 => (b'r', b'R'),
        0x14 => (b't', b'T'),
        0x15 => (b'y', b'Y'),
        0x16 => (b'u', b'U'),
        0x17 => (b'i', b'I'),
        0x18 => (b'o', b'O'),
        0x19 => (b'p', b'P'),
        0x1A => (b'[', b'{'),
        0x1B => (b']', b'}'),
        0x1E => (b'a', b'A'),
        0x1F => (b's', b'S'),
        0x20 => (b'd', b'D'),
        0x21 => (b'f', b'F'),
        0x22 => (b'g', b'G'),
        0x23 => (b'h', b'H'),
        0x24 => (b'j', b'J'),
        0x25 => (b'k', b'K'),
        0x26 => (b'l', b'L'),
        0x27 => (b';', b':'),
        0x28 => (b'\'', b'"'),
        0x29 => (b'`', b'~'),
        0x2B => (b'\\', b'|'),
        0x2C => (b'z', b'Z'),
        0x2D => (b'x', b'X'),
        0x2E => (b'c', b'C'),
        0x2F => (b'v', b'V'),
        0x30 => (b'b', b'B'),
        0x31 => (b'n', b'N'),
        0x32 => (b'm', b'M'),
        0x33 => (b',', b'<'),
        0x34 => (b'.', b'>'),
        0x35 => (b'/', b'?'),
        0x39 => (b' ', b' '),
        _ => return None, // a key we don't handle (F1, Ctrl, ...)
    };
    Some(if shift { shifted } else { normal })
}

/// Restart the computer: ask the keyboard controller to pulse the CPU reset line.
fn reboot() -> ! {
    while inb(KBD_STATUS) & 0x02 != 0 {} // wait until it can take a command
    outb(KBD_STATUS, 0xFE);
    loop {
        halt();
    }
}

// ===========================================================================
// PART 3: interrupts + timer (requirement 3, the new part)
// ===========================================================================
// An "interrupt" is the hardware tapping the CPU on the shoulder: "stop what
// you are doing and run this function now". The timer chip (the PIT) taps the
// CPU 100 times per second. That tap lets the OS take the CPU away from a
// thread that never gives it up = preemption.

const TICK_HZ: u32 = 100; // timer ticks per second (1 tick = 10 ms)
const TIME_SLICE_TICKS: u32 = 100; // a thread may run 50 ticks = 500 ms in a row (long, so a human can watch)

const VECTOR_TIMER: u64 = 32; // timer interrupt number (after remapping)
const VECTOR_YIELD: u64 = 0x30; // our own "I give up the CPU" interrupt

/// One entry of the Interrupt Descriptor Table (IDT): "when interrupt number N
/// happens, jump to this address". Like a router table: event number -> handler.
#[repr(C)]
#[derive(Clone, Copy)]
struct IdtEntry {
    offset_low: u16,
    selector: u16, // which code segment the handler runs in
    ist: u8,
    type_attr: u8, // 0x8E = present, ring 0, interrupt gate
    offset_mid: u16,
    offset_high: u32,
    zero: u32,
}

const NO_ENTRY: IdtEntry =
    IdtEntry { offset_low: 0, selector: 0, ist: 0, type_attr: 0, offset_mid: 0, offset_high: 0, zero: 0 };

static IDT: Global<[IdtEntry; 256]> = Global::new([NO_ENTRY; 256]);

#[repr(C, packed)]
struct IdtPointer {
    limit: u16,
    base: u64,
}

/// The code and stack segment numbers the CPU is using right now.
fn segment_selectors() -> (u16, u16) {
    let cs: u16;
    let ss: u16;
    unsafe {
        asm!("mov {0:x}, cs", "mov {1:x}, ss", out(reg) cs, out(reg) ss,
             options(nomem, nostack, preserves_flags));
    }
    (cs, ss)
}

fn set_gate(vector: usize, handler: u64) {
    let (cs, _) = segment_selectors();
    IDT.get()[vector] = IdtEntry {
        offset_low: handler as u16,
        selector: cs,
        ist: 0,
        type_attr: 0x8E,
        offset_mid: (handler >> 16) as u16,
        offset_high: (handler >> 32) as u32,
        zero: 0,
    };
}

// The interrupt entry points. When an interrupt happens the CPU saves only a
// few registers. These stubs save ALL the registers on the current thread's
// stack, ask Rust (`interrupt_dispatch`) which thread should run next, switch
// to that thread's stack, restore ITS registers and `iretq` - which jumps back
// into that thread exactly where it was interrupted. That stack swap is the
// context switch.
global_asm!(
    r#"
    .macro PUSH_ALL
        push rax
        push rbx
        push rcx
        push rdx
        push rsi
        push rdi
        push rbp
        push r8
        push r9
        push r10
        push r11
        push r12
        push r13
        push r14
        push r15
    .endm

    .macro POP_ALL
        pop r15
        pop r14
        pop r13
        pop r12
        pop r11
        pop r10
        pop r9
        pop r8
        pop rbp
        pop rdi
        pop rsi
        pop rdx
        pop rcx
        pop rbx
        pop rax
    .endm

    .macro SWITCH_STUB name, vec
        .global \name
        \name:
            PUSH_ALL
            mov rdi, \vec
            mov rsi, rsp
            call interrupt_dispatch
            mov rsp, rax
            POP_ALL
            iretq
    .endm

    SWITCH_STUB isr_timer, 32
    SWITCH_STUB isr_yield, 48
    SWITCH_STUB isr_exc6, 6
    SWITCH_STUB isr_exc8, 8
    SWITCH_STUB isr_exc13, 13
    SWITCH_STUB isr_exc14, 14
    "#
);

unsafe extern "C" {
    fn isr_timer();
    fn isr_yield();
    fn isr_exc6();
    fn isr_exc8();
    fn isr_exc13();
    fn isr_exc14();
}

fn idt_init() {
    set_gate(6, isr_exc6 as *const () as usize as u64);
    set_gate(8, isr_exc8 as *const () as usize as u64);
    set_gate(13, isr_exc13 as *const () as usize as u64);
    set_gate(14, isr_exc14 as *const () as usize as u64);
    set_gate(VECTOR_TIMER as usize, isr_timer as *const () as usize as u64);
    set_gate(VECTOR_YIELD as usize, isr_yield as *const () as usize as u64);

    let pointer = IdtPointer {
        limit: (core::mem::size_of::<[IdtEntry; 256]>() - 1) as u16,
        base: IDT.get().as_ptr() as u64,
    };
    unsafe { asm!("lidt [{}]", in(reg) &pointer, options(readonly, nostack, preserves_flags)) };
}

/// The PIC chip forwards hardware interrupts to the CPU. By default it uses
/// numbers that clash with CPU errors, so we move them to 32..47, and mask
/// everything except IRQ0 (the timer). The keyboard stays "polled".
fn pic_init() {
    outb(0x20, 0x11); io_wait(); // start setup of the master PIC
    outb(0xA0, 0x11); io_wait(); // start setup of the slave PIC
    outb(0x21, 32); io_wait(); // master: IRQ0..7  -> interrupts 32..39
    outb(0xA1, 40); io_wait(); // slave:  IRQ8..15 -> interrupts 40..47
    outb(0x21, 4); io_wait(); // master: "slave is connected on IRQ2"
    outb(0xA1, 2); io_wait(); // slave: its connection number
    outb(0x21, 0x01); io_wait(); // 8086 mode
    outb(0xA1, 0x01); io_wait();
    outb(0x21, 0b1111_1110); // master mask: only IRQ0 (timer) allowed
    outb(0xA1, 0xFF); // slave mask: nothing
}

/// Program the timer chip (PIT) to fire `hz` times per second.
fn pit_init(hz: u32) {
    let divisor = (1_193_182 / hz) as u16; // the chip counts at 1.193182 MHz
    outb(0x43, 0x36); // channel 0, repeating mode
    outb(0x40, (divisor & 0xFF) as u8);
    outb(0x40, (divisor >> 8) as u8);
}

fn enable_interrupts() {
    unsafe { asm!("sti", options(nostack)) };
}

// ===========================================================================
// PART 4: threads + preemptive scheduler (requirements 2 and 3)
// ===========================================================================
// A thread = its own stack + a saved stack pointer + a state label.
// The "thread table" below is simply an array of these records.

const MAX_THREADS: usize = 4;
const STACK_SIZE: usize = 32 * 1024;
const FRAME_BYTES: u64 = 20 * 8; // 15 saved registers + 5 values the CPU saves

/// The life cycle of a thread. `Free` just means "this slot is empty".
#[derive(Clone, Copy, PartialEq)]
enum State {
    Free,
    New,        // created, not ready to run yet
    Ready,      // can run, waiting for its turn
    Running,    // currently owns the CPU
    Waiting,    // sleeping until `wake_at`
    Terminated, // finished
}

impl State {
    fn name(self) -> &'static str {
        match self {
            State::Free => "FREE",
            State::New => "NEW",
            State::Ready => "READY",
            State::Running => "RUNNING",
            State::Waiting => "WAITING",
            State::Terminated => "TERMINATED",
        }
    }
}

/// One row of the thread table (like one row in a database table).
#[derive(Clone, Copy)]
struct Thread {
    name: &'static str,
    state: State,
    sp: u64,         // saved stack pointer while the thread is NOT running
    wake_at: u64,    // used when state == Waiting (in timer ticks)
    ticks_used: u64, // how many timer ticks this thread has had the CPU
    cpu_tsc: u64,    // CPU cycles this thread has used (precise, see rdtsc below)
    tid: u32,        // thread id: never reused, goes up by one for every thread created
    entry: fn(),     // the function this thread runs
}

fn nothing() {}

const EMPTY_THREAD: Thread = Thread {
    name: "-",
    state: State::Free,
    sp: 0,
    wake_at: 0,
    ticks_used: 0,
    cpu_tsc: 0,
    tid: 0,
    entry: nothing,
};

/// Each thread needs its own stack. `align(16)` is a CPU requirement.
#[repr(align(16))]
struct Stack([u8; STACK_SIZE]);

const EMPTY_STACK: Stack = Stack([0; STACK_SIZE]);
static STACKS: Global<[Stack; MAX_THREADS]> = Global::new([EMPTY_STACK; MAX_THREADS]);

struct Scheduler {
    threads: [Thread; MAX_THREADS],
    current: usize,   // index of the thread that is running right now
    tick: u64,        // the clock: goes up by one on every timer interrupt
    slice_left: u32,  // ticks the running thread may still use
    verbose: bool,    // print every state change? (the demos turn this on)
    run_since: u64,   // cycle counter when the running thread got the CPU
}

static SCHED: Global<Scheduler> = Global::new(Scheduler {
    threads: [EMPTY_THREAD; MAX_THREADS],
    current: 0,
    tick: 0,
    slice_left: TIME_SLICE_TICKS,
    verbose: false,
    run_since: 0,
});

// --- precise CPU time ----------------------------------------------------------
// The timer only ticks every 10 ms, so counting ticks cannot see a thread that runs
// for a few microseconds. The CPU also has a cycle counter (rdtsc). The scheduler
// reads it at every switch and adds the difference to the thread that was running.
// To turn cycles into milliseconds, _start() measures how many cycles pass in 100 ms.

static TSC_PER_MS: Global<u64> = Global::new(1);
static NEXT_TID: Global<u32> = Global::new(1);

fn rdtsc() -> u64 {
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// Count the cycles in 100 ms (10 timer ticks) to learn the speed of the counter.
fn calibrate_tsc() {
    let t0 = ticks();
    while ticks() == t0 {
        halt(); // wait for a tick edge, so we start exactly on one
    }
    let start = ticks();
    let c0 = rdtsc();
    while ticks() < start + 10 {
        halt();
    }
    let c1 = rdtsc();
    *TSC_PER_MS.get() = ((c1 - c0) / 100).max(1);
}

/// Cycles -> hundredths of a millisecond (so 31 means 0.31 ms).
fn cycles_to_centi_ms(cycles: u64) -> u64 {
    (cycles as u128 * 100 / (*TSC_PER_MS.get()) as u128) as u64
}

/// Thread 0 is "the shell": the code that is already running when the kernel starts.
fn sched_init() {
    let s = SCHED.get();
    s.threads[0] = Thread {
        name: "shell",
        state: State::Running,
        sp: 0,
        wake_at: 0,
        ticks_used: 0,
        cpu_tsc: 0,
        tid: 0,
        entry: nothing,
    };
    s.current = 0;
    s.run_since = rdtsc();
}

/// Read the clock. `read_volatile` so the compiler re-reads it every time
/// (the timer interrupt changes it behind the compiler's back).
fn ticks() -> u64 {
    unsafe { core::ptr::read_volatile(&SCHED.get().tick) }
}

/// Change a thread's state. In verbose mode, print the change (not for the shell,
/// otherwise the screen would be flooded).
fn set_state(id: usize, new: State) {
    let s = SCHED.get();
    let old = s.threads[id].state;
    // CPU time is counted only while a thread is Running: write the segment down when
    // it stops running, and start a new one when it starts. (A thread that sleeps still
    // loops in yield_now() when nobody else is ready; that idle spinning is NOT its CPU time.)
    let now_c = rdtsc();
    if old == State::Running && new != State::Running {
        s.threads[id].cpu_tsc += now_c - s.run_since;
    }
    if new == State::Running && old != State::Running {
        s.run_since = now_c;
    }
    s.threads[id].state = new;
    if s.verbose && id != 0 {
        let name = s.threads[id].name;
        cprintln!(0x0E, "  [sched] {:<8} {} -> {}", name, old.name(), new.name());
    }
}

fn state_of(id: usize) -> State {
    SCHED.get().threads[id].state
}

/// First function every new thread runs. It calls the thread's own function and
/// then marks the thread as Terminated.
extern "C" fn thread_start() -> ! {
    let entry = {
        let s = SCHED.get();
        s.threads[s.current].entry
    };
    entry();
    exit_current()
}

// --- history of finished threads -----------------------------------------------
// A thread slot is reused (and wiped) when a new thread is created. Just before that,
// the finished run is added to this table, one row per thread NAME, so 'threads' can
// show how many times a thread ran and the total CPU time of all its runs.

const MAX_HISTORY: usize = 12;

#[derive(Clone, Copy)]
struct History {
    name: &'static str,
    runs: u32,         // how many times a thread with this name has finished
    cpu_tsc: u64,      // CPU cycles of all those runs added together
    peak_stack: usize, // deepest stack use seen in any of those runs
    last_tid: u32,     // id of the most recent run
}

const EMPTY_HISTORY: History = History { name: "-", runs: 0, cpu_tsc: 0, peak_stack: 0, last_tid: 0 };

struct HistoryTable {
    rows: [History; MAX_HISTORY],
    count: usize,
}

static HISTORY: Global<HistoryTable> = Global::new(HistoryTable { rows: [EMPTY_HISTORY; MAX_HISTORY], count: 0 });

/// Move the finished thread in slot `id` into the history. Called right before
/// its slot is wiped (reap_terminated / spawn), so no run disappears unseen.
fn record_history(id: usize) {
    without_interrupts(|| {
        let t = SCHED.get().threads[id];
        let peak = stack_peak(id);
        let h = HISTORY.get();
        let idx = match (0..h.count).find(|&i| h.rows[i].name == t.name) {
            Some(i) => i,
            None => {
                if h.count == MAX_HISTORY {
                    return; // history is full: forget this run (very unlikely)
                }
                h.rows[h.count] = History { name: t.name, runs: 0, cpu_tsc: 0, peak_stack: 0, last_tid: 0 };
                h.count += 1;
                h.count - 1
            }
        };
        let row = &mut h.rows[idx];
        row.runs += 1;
        row.cpu_tsc += t.cpu_tsc;
        row.peak_stack = row.peak_stack.max(peak);
        row.last_tid = t.tid;
    });
}

/// How many ticks of the CURRENT quantum the running thread has used so far.
/// (slice_left counts down from TIME_SLICE_TICKS at the start of every turn.)
fn turn_used_ticks() -> u64 {
    without_interrupts(|| (TIME_SLICE_TICKS - SCHED.get().slice_left) as u64)
}

/// Create a thread: pick a free slot and build a fake "interrupted" state on its
/// stack, so that the first time the scheduler switches to it, `iretq` jumps
/// into `thread_start`. Then New -> Ready.
fn spawn(name: &'static str, entry: fn()) -> Option<usize> {
    without_interrupts(|| -> Option<usize> {
        let id = {
            let s = SCHED.get();
            (1..MAX_THREADS).find(|&i| matches!(s.threads[i].state, State::Free | State::Terminated))?
        };
        if SCHED.get().threads[id].state == State::Terminated {
            record_history(id); // the old run is about to be overwritten
        }
        let (cs, ss) = segment_selectors();

        let stack_top = STACKS.get()[id].0.as_ptr() as u64 + STACK_SIZE as u64;
        STACKS.get()[id].0.fill(0); // clean stack, so stack_peak() measures only this thread
        STACKS.get()[id].0.fill(0); // clean stack, so stack_peak() measures only this thread
        let frame = stack_top - FRAME_BYTES;
        let words = frame as *mut u64;
        unsafe {
            for i in 0..15 {
                words.add(i).write(0); // r15 ... rax start at 0
            }
            words.add(15).write(thread_start as *const () as usize as u64); // rip: where to start
            words.add(16).write(cs as u64); // code segment
            words.add(17).write(0x202); // flags: bit 9 = interrupts ON for the thread
            words.add(18).write(frame - 8); // the thread's own stack pointer
            words.add(19).write(ss as u64); // stack segment
            ((frame - 8) as *mut u64).write(0); // fake return address for thread_start
        }

        let tid = *NEXT_TID.get();
        *NEXT_TID.get() = tid + 1;
        SCHED.get().threads[id] =
            Thread { name, state: State::New, sp: frame, wake_at: 0, ticks_used: 0, cpu_tsc: 0, tid, entry };
        set_state(id, State::Ready); // logs "NEW -> READY" in verbose mode
        Some(id)
    })
}

/// Give up the CPU voluntarily: trigger our own interrupt (number 0x30). The
/// scheduler then marks this thread Ready and runs somebody else.
fn yield_now() {
    unsafe { asm!("int 0x30") };
}

/// Sleep for `ticks` timer ticks (Running -> Waiting -> Ready -> Running).
fn sleep(ticks_to_sleep: u64) {
    let cur = without_interrupts(|| {
        let cur = SCHED.get().current;
        SCHED.get().threads[cur].wake_at = SCHED.get().tick + ticks_to_sleep;
        set_state(cur, State::Waiting);
        cur
    });
    while without_interrupts(|| state_of(cur)) == State::Waiting {
        yield_now();
    }
}

/// Finish the current thread for good.
fn exit_current() -> ! {
    without_interrupts(|| {
        let cur = SCHED.get().current;
        set_state(cur, State::Terminated);
    });
    loop {
        yield_now(); // a terminated thread is never picked again
    }
}

/// The scheduler (Round Robin = take turns in order). It runs INSIDE an
/// interrupt: `saved_sp` points at the registers of the thread that was just
/// interrupted, and the value we return is the stack of the thread to run next.
///   timer = true  -> the timer ticked: update the clock, wake sleepers, and
///                    take the CPU away if the time slice is used up (PREEMPTION)
///   timer = false -> the thread called yield_now() itself
fn schedule_from_interrupt(saved_sp: u64, timer: bool) -> u64 {
    let cur = SCHED.get().current;
    SCHED.get().threads[cur].sp = saved_sp;
    if timer {
        SCHED.get().tick += 1;
        let now = SCHED.get().tick;
        if state_of(cur) == State::Running {
            SCHED.get().threads[cur].ticks_used += 1;
        }
        // wake up sleepers whose time has come
        for i in 0..MAX_THREADS {
            let t = SCHED.get().threads[i];
            if t.state == State::Waiting && now >= t.wake_at {
                set_state(i, State::Ready);
            }
        }
        let s = SCHED.get();
        if s.slice_left > 0 {
            s.slice_left -= 1;
        }
        if s.threads[cur].state == State::Running && s.slice_left > 0 {
            return saved_sp; // still has time left: no switch
        }
    }

    // Look for ANOTHER thread that is ready, starting after the current one.
    let other = {
        let s = SCHED.get();
        (1..MAX_THREADS).map(|off| (cur + off) % MAX_THREADS).find(|&i| s.threads[i].state == State::Ready)
    };

    match other {
        Some(next) => {
            if state_of(cur) == State::Running {
                set_state(cur, State::Ready); // took the CPU away (or it yielded)
            }
            set_state(next, State::Running);
            let s = SCHED.get();
            s.current = next;
            s.slice_left = TIME_SLICE_TICKS;
            s.threads[next].sp
        }
        None => {
            // Nobody else wants the CPU: the current thread simply continues.
            if state_of(cur) == State::Ready {
                set_state(cur, State::Running); // it was just woken up
            }
            SCHED.get().slice_left = TIME_SLICE_TICKS;
            saved_sp
        }
    }
}

/// Called from the assembly stubs. Returns the stack pointer to continue with.
#[unsafe(no_mangle)]
extern "C" fn interrupt_dispatch(vector: u64, saved_sp: u64) -> u64 {
    match vector {
        VECTOR_TIMER => {
            outb(0x20, 0x20); // tell the PIC "I handled it", or it never ticks again
            schedule_from_interrupt(saved_sp, true)
        }
        VECTOR_YIELD => schedule_from_interrupt(saved_sp, false),
        _ => cpu_exception(vector, saved_sp),
    }
}

/// The CPU itself reported an error (bad instruction, bad memory access, ...).
fn cpu_exception(vector: u64, saved_sp: u64) -> ! {
    let base = saved_sp as *const u64;
    // exceptions 8, 10-14 and 17 push an extra "error code" before the saved rip
    let (err, rip) = if matches!(vector, 8 | 10 | 11 | 12 | 13 | 14 | 17) {
        unsafe { (base.add(15).read(), base.add(16).read()) }
    } else {
        unsafe { (0, base.add(15).read()) }
    };
    cprintln!(0x4F, " CPU EXCEPTION {} err={:#x} rip={:#x} ", vector, err, rip);
    loop {
        halt();
    }
}

// --- demo threads -----------------------------------------------------------

/// Thread A of the "demo": two steps, sleeping 1 second in between.
/// (Kept short on purpose, so the whole demo fits on one screen.)
fn worker_counter() {
    println!("    [counter] step 1 -> count = 10");
    sleep(100); // 1.0 s
    println!("    [counter] step 2 -> count = 20");
}

/// Thread B of the "demo": a different job (sums squares), sleeping 1.7 seconds.
fn worker_squares() {
    println!("    [squares] 1^2 added -> sum = 1");
    sleep(170); // 1.7 s
    println!("    [squares] 2^2 added -> sum = 5");
}


/// How many timer ticks the RUNNING thread has used the CPU so far.
/// (Its own CPU time, not the wall clock: the wall clock keeps running while
/// the other threads have their turn.)
/// CPU cycles the running thread has used so far (precise, see rdtsc above).
fn my_cpu_cycles() -> u64 {
    without_interrupts(|| {
        let s = SCHED.get();
        let t = s.threads[s.current];
        t.cpu_tsc + if t.state == State::Running { rdtsc() - s.run_since } else { 0 }
    })
}

fn my_cpu_ticks() -> u64 {
    without_interrupts(|| {
        let s = SCHED.get();
        s.threads[s.current].ticks_used
    })
}

/// A CPU-hungry thread. It NEVER calls yield_now() or sleep(). It only
/// busy-loops, and prints ONE line each time it gets the CPU (= one turn).
/// A turn lasts one time slice, so turn N starts when the thread has used
/// (N-1) x TIME_SLICE_TICKS of CPU. If the screen shows A, B and C taking
/// turns anyway, it is the timer interrupt (not the threads) doing it.
fn is_prime(n: u64) -> bool {
    if n < 2 {
        return false;
    }
    let mut d = 2;
    while d * d <= n {
        if n % d == 0 {
            return false;
        }
        d += 1;
    }
    true
}

/// How many steps the Collatz sequence of `n` needs to reach 1
/// (n even -> n/2, n odd -> 3n+1).
fn collatz_steps(mut n: u64) -> u64 {
    let mut steps = 0;
    while n != 1 {
        n = if n % 2 == 0 { n / 2 } else { 3 * n + 1 };
        steps += 1;
    }
    steps
}

// How much work each thread must do. The work is FIXED, so the CPU time each
// thread needs is DIFFERENT: it depends on how heavy its work is.
const WORK_A: u64 = 600_000; // test the numbers 2..600000 for primes
const WORK_B: u64 = 10_000_000; // add up the squares of 2..10000000
const WORK_C: u64 = 300_000; // Collatz chain of every number 2..300000

/// A CPU-hungry thread with a simple purpose. It NEVER calls yield_now() or
/// sleep(): it keeps working until its job is done, and only the timer
/// interrupt moves it off the CPU. It prints ONE line each time it gets the CPU.
/// kind 0 = count primes, 1 = add up squares, 2 = find the longest Collatz chain.
fn hog(label: &'static str, color: u8, kind: u8, limit: u64) {
    let mut turn: u32 = 0;
    let mut last_tick: u64 = 0;
    let mut last_left: u32 = 0;
    let mut turn_start_c: u64 = 0; // cycle count when this turn began
    let mut n: u64 = 1; // the number being looked at
    let mut result: u128 = 0; // u128 = a very big number, the sum of squares cannot overflow
    while n < limit {
        let now = ticks();
        if now != last_tick {
            // once per tick, look at the scheduler's countdown of my quantum
            last_tick = now;
            let left = without_interrupts(|| SCHED.get().slice_left);
            // the countdown goes DOWN every tick; if it went UP, the scheduler
            // has started a fresh quantum for me = a new turn (even if no other
            // thread was waiting, so there was nobody to switch to)
            if turn == 0 || left > last_left {
                turn += 1;
                turn_start_c = my_cpu_cycles();
                cprintln!(color, "  [{:>5} ms] thread {} is running   (turn {}, CPU used {} ms)", ms(now), label, turn, ms(my_cpu_ticks()));
            }
            last_left = left;
        }
        // the real work: look at one more number
        n += 1;
        match kind {
            0 => {
                if is_prime(n) {
                    result += 1;
                }
            }
            1 => result += (n as u128) * (n as u128),
            _ => result = result.max(collatz_steps(n) as u128),
        }
    }
    let what = match kind {
        0 => "primes found",
        1 => "sum of squares",
        _ => "longest Collatz chain",
    };
    // it finished its job: say, on the same line, how much of its last quantum it needed
    let quantum = ms(TIME_SLICE_TICKS as u64);
    if turn_used_ticks() >= TIME_SLICE_TICKS as u64 {
        cprintln!(color, "  thread {}: {} = {} (used all {} ms)", label, what, result, quantum);
    } else {
        let c = cycles_to_centi_ms(my_cpu_cycles() - turn_start_c);
        cprintln!(color, "  thread {}: {} = {} (done in {}.{:02} of {} ms)", label, what, result, c / 100, c % 100, quantum);
    }
}

fn hog_a() {
    hog("A", 0x0B, 0, WORK_A); // counts primes
    hog("A", 0x0B, 0, WORK_A); // counts primes
}
fn hog_b() {
    hog("B", 0x0E, 1, WORK_B); // adds up squares
    hog("B", 0x0E, 1, WORK_B); // adds up squares
}
fn hog_c() {
    hog("C", 0x0A, 2, WORK_C); // longest Collatz chain
    hog("C", 0x0A, 2, WORK_C); // longest Collatz chain
}

fn any_other_thread_alive() -> bool {
    without_interrupts(|| {
        let s = SCHED.get();
        (1..MAX_THREADS)
            .any(|i| matches!(s.threads[i].state, State::New | State::Ready | State::Running | State::Waiting))
    })
}

// ===========================================================================
// PART 5: boot screen (your original code)
// ===========================================================================

/// Print a "[ OK ] message" line.
fn status(row: usize, text: &[u8]) {
    print_at(row, 20, b"[", 0x07);
    print_at(row, 21, b" OK ", 0x0A); // light green
    print_at(row, 25, b"]", 0x07);
    print_at(row, 27, text, 0x07);
}

/// Animated loading bar on the given row.
fn loading_bar(row: usize) {
    let col = 20;
    let width = 40;

    put(row, col, b'[', 0x07);
    put(row, col + width + 1, b']', 0x07);

    for i in 0..width {
        put(row, col + 1 + i, BLOCK_SHADE, 0x08); // empty bar: dark gray
    }
    for i in 0..width {
        put(row, col + 1 + i, BLOCK_FULL, 0x0A); // fill it up: light green
        sleep(2); // 2 timer ticks = 20 ms per step, 40 steps = 0.8 s on any computer
    }
}

// ASCII art banner ("TETRA"). Raw byte strings so backslashes need no escaping.
static BANNER: [&[u8]; 5] = [
    br" _____ _____ _____ ____      _    ",
    br"|_   _| ____|_   _|  _ \    / \   ",
    br"  | | |  _|   | | | |_) |  / _ \  ",
    br"  | | | |___  | | |  _ <  / ___ \ ",
    br"  |_| |_____| |_| |_| \_\/_/   \_\",
];
static BANNER_COLORS: [u8; 5] = [0x0F, 0x0B, 0x0B, 0x03, 0x03];

fn boot_screen() {
    clear(0x00);
    draw_frame(0x09);

    for (i, line) in BANNER.iter().enumerate() {
        print_centered(3 + i, line, BANNER_COLORS[i]);
    }
    print_centered(9, b"Tetra - a tiny operating system in Rust", 0x0E);

    status(12, b"VGA text mode ready");
    status(13, b"PS/2 keyboard driver ready");
    status(14, b"Timer interrupt ready (100 Hz)");
    status(15, b"Preemptive scheduler ready");

    loading_bar(18);

    print_centered(21, b"Welcome to Tetra!", 0x0F);
    print_centered(22, b"Press any key to open the shell", 0x07);

    read_char();
}

// ===========================================================================
// NO 4: Sinkronisasi (mutex)
// ===========================================================================

// Test switch: when true, every mutex deliberately "forgets" to refuse, so we
// can prove that the tests really notice a broken mutex (command: synctest broken).
static BROKEN_MUTEX: Global<bool> = Global::new(false);

struct Mutex {
    name: &'static str,
    owner: Global<Option<usize>>, // id thread pemegang kunci (None = bebas)
}

impl Mutex {
    const fn new(name: &'static str) -> Self {
        Mutex { name, owner: Global::new(None) }
    }

    fn try_lock(&self) -> bool {
        without_interrupts(|| {
            let me = SCHED.get().current;
            let owner = self.owner.get();
            if owner.is_some() && !*BROKEN_MUTEX.get() {
                false
            } else {
                *owner = Some(me);
                true
            }
        })
    }

    fn lock(&self) {
        while !self.try_lock() {
            sleep(1);
        }
    }

    fn lock_timeout(&self, limit: u64) -> bool {
        let deadline = ticks() + limit;
        while !self.try_lock() {
            if ticks() >= deadline {
                return false;
            }
            sleep(1);
        }
        true
    }

    fn unlock(&self) {
        without_interrupts(|| {
            let me = SCHED.get().current;
            let owner = self.owner.get();
            if *owner == Some(me) {
                *owner = None;
            }
        });
    }

    fn force_unlock(&self) {
        without_interrupts(|| *self.owner.get() = None);
    }

    fn owner(&self) -> Option<usize> {
        without_interrupts(|| *self.owner.get())
    }
}

const SYNC_ROUNDS: u64 = 100;
static SHARED_COUNTER: Global<u64> = Global::new(0);
static COUNTER_LOCK: Mutex = Mutex::new("counter");
static USE_LOCK: Global<bool> = Global::new(false);

fn counter_worker() {
    let use_lock = *USE_LOCK.get();
    for _ in 0..SYNC_ROUNDS {
        if use_lock {
            COUNTER_LOCK.lock();
        }
        let tmp = unsafe { core::ptr::read_volatile(SHARED_COUNTER.get() as *const u64) };
        yield_now(); // thread lain bisa jalan tepat di sini
        unsafe { core::ptr::write_volatile(SHARED_COUNTER.get() as *mut u64, tmp + 1) };
        if use_lock {
            COUNTER_LOCK.unlock();
        }
    }
}

fn counter_a() {
    counter_worker();
}
fn counter_b() {
    counter_worker();
}

fn run_counter_round(with_lock: bool) -> u64 {
    reap_terminated();
    *SHARED_COUNTER.get() = 0;
    *USE_LOCK.get() = with_lock;
    COUNTER_LOCK.force_unlock();
    if spawn("inc-A", counter_a).is_none() || spawn("inc-B", counter_b).is_none() {
        println!("No free thread slot!");
        return 0;
    }
    wait_for_threads();
    *SHARED_COUNTER.get()
}

fn cmd_synctest(arg: &str) {
    let broken = arg == "broken";
    clear_console();
    let expected = 2 * SYNC_ROUNDS;
    println!("== Synchronization test: 2 threads x {} increments ==", SYNC_ROUNDS);
    if broken {
        cprintln!(0x0E, "(BROKEN MODE: mutex sabotaged on purpose, the test must FAIL)");
    }
    println!("Expected final counter = {}", expected);
    println!();

    println!("1. WITHOUT mutex:");
    let r1 = run_counter_round(false);
    if r1 == expected {
        println!("   counter = {} (no race seen this time)", r1);
    } else {
        cprintln!(0x0C, "   counter = {}  <- RACE CONDITION ({} updates lost)", r1, expected - r1);
    }
    println!();

    println!("2. WITH mutex (lock before read, unlock after write):");
    *BROKEN_MUTEX.get() = broken;
    let r2 = run_counter_round(true);
    *BROKEN_MUTEX.get() = false;
    if r2 == expected {
        cprintln!(0x0A, "   counter = {}  <- CONSISTENT, no update lost", r2);
    } else {
        cprintln!(0x0C, "   counter = {}  <- {} updates lost even WITH the lock", r2, expected - r2);
    }
    println!();

    if r1 == expected {
        cprintln!(0x0E, "VERDICT: INCONCLUSIVE - no race happened in step 1, run again");
    } else if r2 == expected {
        cprintln!(0x0A, "VERDICT: PASS - race without lock, no loss with lock");
    } else {
        cprintln!(0x0C, "VERDICT: FAIL - THE MUTEX IS BROKEN (updates lost with lock)");
    }
}

// ===========================================================================
// NO 5: Deadlock
// ===========================================================================

static LOCK_A: Mutex = Mutex::new("A");
static LOCK_B: Mutex = Mutex::new("B");
const DEADLOCK_TIMEOUT: u64 = 150; // 1.5 detik, lalu thread menyerah & melapor
static STUCK_COUNT: Global<u32> = Global::new(0);

fn deadlock_worker(me: &'static str, first: &Mutex, second: &Mutex) {
    println!("  [{}] lock {} ...", me, first.name);
    first.lock();
    println!("  [{}] holds {}, now wants {}", me, first.name, second.name);
    sleep(30); // 0.3 s
    if second.lock_timeout(DEADLOCK_TIMEOUT) {
        cprintln!(0x0A, "  [{}] got {} and {} -> work done", me, first.name, second.name);
        second.unlock();
    } else {
        cprintln!(0x0C, "  [{}] STUCK: waiting for {} (held by the other thread)", me, second.name);
        without_interrupts(|| *STUCK_COUNT.get() += 1);
        // tetap pegang kunci pertama sampai thread satunya juga STUCK
        let limit = ticks() + 100;
        while without_interrupts(|| *STUCK_COUNT.get()) < 2 && ticks() < limit {
            sleep(1);
        }
    }
    first.unlock();
}

// Versi deadlock: urutan kunci berlawanan
fn dl_x() {
    deadlock_worker("X", &LOCK_A, &LOCK_B);
}
fn dl_y_bad() {
    deadlock_worker("Y", &LOCK_B, &LOCK_A);
}
// Versi aman: urutan kunci sama
fn dl_y_good() {
    deadlock_worker("Y", &LOCK_A, &LOCK_B);
}

fn owner_text(m: &Mutex) -> &'static str {
    match m.owner() {
        Some(1) => "thread X",
        Some(2) => "thread Y",
        Some(0) => "shell",
        Some(_) => "other thread",
        None => "nobody",
    }
}

fn cmd_deadlock(arg: &str) {
    let broken = arg == "broken";

    // ---- part 1: opposite lock order, a deadlock must happen ----
    clear_console();
    println!("== Deadlock demo, part 1/2 ==");
    println!("X: lock A -> B     Y: lock B -> A   (opposite order)");
    reap_terminated();
    LOCK_A.force_unlock();
    LOCK_B.force_unlock();
    *STUCK_COUNT.get() = 0;
    if spawn("X", dl_x).is_none() || spawn("Y", dl_y_bad).is_none() {
        println!("No free thread slot!");
        return;
    }
    sleep(70);
    cprintln!(0x0E, "   Snapshot: A held by {}, B held by {}", owner_text(&LOCK_A), owner_text(&LOCK_B));
    wait_for_threads();
    let deadlock_seen = without_interrupts(|| *STUCK_COUNT.get()) >= 2;
    if deadlock_seen {
        cprintln!(0x0C, "   => DEADLOCK: X waits for B, Y waits for A (circular wait).");
        cprintln!(0x07, "      (the kernel broke it with a timeout)");
    } else {
        cprintln!(0x0A, "   => No deadlock happened this time.");
    }
    println!();

    // ---- part 2: the fix (or, in broken mode, NO fix) ----
    if broken {
        println!("== Part 2/2 (BROKEN MODE): fix NOT applied, opposite order again ==");
    } else {
        println!("== Part 2/2: fix = both lock A first, then B ==");
    }
    reap_terminated();
    LOCK_A.force_unlock();
    LOCK_B.force_unlock();
    *STUCK_COUNT.get() = 0;
    let y: fn() = if broken { dl_y_bad } else { dl_y_good };
    if spawn("X", dl_x).is_none() || spawn("Y", y).is_none() {
        println!("No free thread slot!");
        return;
    }
    wait_for_threads();
    let fixed = without_interrupts(|| *STUCK_COUNT.get()) == 0;
    if fixed {
        cprintln!(0x0A, "   => No circular wait possible: both finished.");
    } else {
        cprintln!(0x0C, "   => STILL STUCK: the fix does not work.");
    }
    println!();
    if !deadlock_seen {
        cprintln!(0x0E, "VERDICT: INCONCLUSIVE - part 1 did not deadlock, run again");
    } else if fixed {
        cprintln!(0x0A, "VERDICT: PASS - deadlock reproduced, then prevented by lock order");
    } else {
        cprintln!(0x0C, "VERDICT: FAIL - the deadlock fix is BROKEN (still stuck)");
    }
    cprintln!(0x0E, "Tip: PgUp/PgDn scroll back to part 1, End = back to prompt.");
}

// ===========================================================================
// PART 5b: memory allocator (requirement 6)
// ===========================================================================
// Design: one fixed heap of 64 KB, described by a table of blocks.
// Every block is either USED or FREE.
//   alloc: first-fit (take the first free block that is big enough),
//          split it if it is bigger than needed.
//   free : mark the block free, then merge it with free neighbours
//          (coalescing) so the heap does not fall apart into tiny holes.
// If nothing fits, alloc returns None. The kernel does not crash.

mod allocator {
    use super::{without_interrupts, Global};

    pub const HEAP_SIZE: usize = 64 * 1024; // total heap size in bytes
    const MAX_BLOCKS: usize = 64; // max number of blocks the table can describe
    const ALIGN: usize = 16; // every block size is a multiple of 16 bytes

    /// The raw memory that alloc() hands out.
    #[repr(align(16))]
    struct Heap([u8; HEAP_SIZE]);
    static HEAP: Global<Heap> = Global::new(Heap([0; HEAP_SIZE]));

    /// One row of the block table: where it starts, how big, used or free.
    #[derive(Clone, Copy)]
    struct Block {
        offset: usize,
        size: usize,
        used: bool,
    }

    struct Allocator {
        blocks: [Block; MAX_BLOCKS], // always sorted by offset, covers the whole heap
        count: usize,                // how many rows of the table are in use
        failed: usize,               // how many allocations were refused (out of memory)
    }

    static ALLOCATOR: Global<Allocator> = Global::new(Allocator::new());

    fn round_up(n: usize) -> usize {
        (n + ALIGN - 1) / ALIGN * ALIGN
    }

    /// The size of the block that alloc(n) really reserves (n rounded up to 16).
    pub fn block_size(n: usize) -> usize {
        round_up(n)
    }

    /// The `n`-th used block in the table (0 = first): its address and size.
    /// Used by 'meminfo' to list who holds what.
    pub fn nth_used_block(n: usize) -> Option<(usize, usize)> {
        without_interrupts(|| {
            let a = ALLOCATOR.get();
            let base = HEAP.get().0.as_ptr() as usize;
            let mut seen = 0;
            for i in 0..a.count {
                let b = a.blocks[i];
                if b.used {
                    if seen == n {
                        return Some((base + b.offset, b.size));
                    }
                    seen += 1;
                }
            }
            None
        })
    }

    impl Allocator {
        const fn new() -> Self {
            let mut blocks = [Block { offset: 0, size: 0, used: false }; MAX_BLOCKS];
            blocks[0] = Block { offset: 0, size: HEAP_SIZE, used: false }; // one big free block
            Allocator { blocks, count: 1, failed: 0 }
        }

        /// Remove row `idx` from the table (shift the rows after it one step up).
        fn remove(&mut self, idx: usize) {
            let mut j = idx;
            while j + 1 < self.count {
                self.blocks[j] = self.blocks[j + 1];
                j += 1;
            }
            self.count -= 1;
        }

        fn alloc(&mut self, size: usize) -> Option<usize> {
            if size == 0 {
                return None;
            }
            let need = round_up(size);

            let mut i = 0;
            while i < self.count {
                let b = self.blocks[i];
                if !b.used && b.size >= need {
                    let rest = b.size - need;
                    if rest > 0 && self.count < MAX_BLOCKS {
                        // split: shift rows down to make room for the leftover block
                        let mut j = self.count;
                        while j > i + 1 {
                            self.blocks[j] = self.blocks[j - 1];
                            j -= 1;
                        }
                        self.blocks[i + 1] = Block { offset: b.offset + need, size: rest, used: false };
                        self.count += 1;
                        self.blocks[i].size = need;
                    }
                    self.blocks[i].used = true;
                    return Some(self.blocks[i].offset);
                }
                i += 1;
            }

            self.failed += 1; // nothing fits: report failure, do NOT crash
            None
        }

        fn free(&mut self, offset: usize) -> bool {
            let mut i = 0;
            while i < self.count {
                if self.blocks[i].offset == offset {
                    if !self.blocks[i].used {
                        return false; // double free: already free
                    }
                    self.blocks[i].used = false;

                    // merge with the next block if it is free too
                    if i + 1 < self.count && !self.blocks[i + 1].used {
                        self.blocks[i].size += self.blocks[i + 1].size;
                        self.remove(i + 1);
                    }
                    // merge with the previous block if it is free too
                    if i > 0 && !self.blocks[i - 1].used {
                        self.blocks[i - 1].size += self.blocks[i].size;
                        self.remove(i);
                    }
                    return true;
                }
                i += 1;
            }
            false // no block starts at this address
        }
    }

    // Public functions. without_interrupts = the timer cannot switch threads
    // while the block table is being changed (otherwise two threads could
    // corrupt it).

    /// Ask for `size` bytes. Returns a pointer, or None if there is no room.
    pub fn alloc(size: usize) -> Option<*mut u8> {
        without_interrupts(|| -> Option<*mut u8> {
            let offset = ALLOCATOR.get().alloc(size)?;
            Some(unsafe { HEAP.get().0.as_mut_ptr().add(offset) })
        })
    }

    /// Give a block back. Returns false if the pointer is not a used block.
    pub fn free(ptr: *mut u8) -> bool {
        without_interrupts(|| {
            let base = HEAP.get().0.as_ptr() as usize;
            let addr = ptr as usize;
            if addr < base || addr >= base + HEAP_SIZE {
                return false;
            }
            ALLOCATOR.get().free(addr - base)
        })
    }

    pub struct Stats {
        pub total: usize,
        pub used: usize,
        pub free: usize,
        pub blocks: usize,
        pub largest_free: usize,
        pub failed: usize,
    }

    pub fn stats() -> Stats {
        without_interrupts(|| {
            let a = ALLOCATOR.get();
            let mut used = 0;
            let mut free = 0;
            let mut largest = 0;
            for i in 0..a.count {
                let b = a.blocks[i];
                if b.used {
                    used += b.size;
                } else {
                    free += b.size;
                    if b.size > largest {
                        largest = b.size;
                    }
                }
            }
            Stats { total: HEAP_SIZE, used, free, blocks: a.count, largest_free: largest, failed: a.failed }
        })
    }
}

// ===========================================================================
// PART 5d: users + access control (requirement 8)
// ===========================================================================
// Dua user: guest (default) dan root. File bertanda read-only hanya boleh
// diubah/dihapus oleh root. Pengecekan dilakukan di dalam vfs (kernel),
// jadi shell tidak bisa melewatinya.

#[derive(Clone, Copy, PartialEq)]
enum User {
    Root,
    Guest,
}

impl User {
    fn name(self) -> &'static str {
        match self {
            User::Root => "root",
            User::Guest => "guest",
        }
    }
}

const ROOT_PASSWORD: &str = "tetra";
static USER: Global<User> = Global::new(User::Guest);

fn is_root() -> bool {
    *USER.get() == User::Root
}

// ===========================================================================
// PART 5c: RAM file system (requirement 7)
// ===========================================================================
// A flat table of up to 16 files. The file NAME lives in the table; the file
// CONTENT lives in the heap (allocated with allocator::alloc), so creating and
// deleting files changes the memory numbers shown by 'meminfo'.
// Everything is in RAM, so all files disappear when the computer restarts.

mod vfs {
     use super::{allocator, is_root, without_interrupts, Global}; // 8

    pub const MAX_FILES: usize = 16; // rows in the file table
    pub const NAME_MAX: usize = 16; // longest file name
    pub const FILE_MAX: usize = 1024; // largest file content in bytes

    /// One row of the file table.
    #[derive(Clone, Copy)]
    struct File {
        used: bool,
        name: [u8; NAME_MAX],
        name_len: usize,
        data: *mut u8, // where the content is in the heap (null = empty file)
        len: usize,    // content size in bytes
        readonly: bool, // 8
    }

   const EMPTY: File =
        File { used: false, name: [0; NAME_MAX], name_len: 0, data: core::ptr::null_mut(), len: 0, readonly: false };
    static FILES: Global<[File; MAX_FILES]> = Global::new([EMPTY; MAX_FILES]); // 8

    #[derive(Clone, Copy, PartialEq)]
    pub enum Error {
        NotFound,
        Exists,
        TableFull,
        NameInvalid,
        TooBig,
        Denied, // 8
        NoMemory,
    }

    impl Error {
        pub fn text(self) -> &'static str {
            match self {
                Error::NotFound => "no such file",
                Error::Exists => "file already exists",
                Error::TableFull => "file table is full",
                Error::NameInvalid => "invalid name (1-16 visible characters, no spaces)",
                Error::TooBig => "file too large (max 1024 bytes)",
                Error::NoMemory => "out of memory (heap is full)",
                Error::Denied => "permission denied", // 8
            }
        }
    }

    fn valid_name(name: &str) -> bool {
        let b = name.as_bytes();
        !b.is_empty() && b.len() <= NAME_MAX && b.iter().all(|&c| (0x21..=0x7e).contains(&c))
    }

    /// Find the table row that has this name.
    fn find(files: &[File; MAX_FILES], name: &str) -> Option<usize> {
        let n = name.as_bytes();
        (0..MAX_FILES).find(|&i| files[i].used && &files[i].name[..files[i].name_len] == n)
    }

    // The public functions switch the timer off while they work
    // (without_interrupts), so a thread switch cannot corrupt the table.

    /// CREATE: add an empty file.
    pub fn create(name: &str) -> Result<(), Error> {
        without_interrupts(|| -> Result<(), Error> {
            if !valid_name(name) {
                return Err(Error::NameInvalid);
            }
            let files = FILES.get();
            if find(files, name).is_some() {
                return Err(Error::Exists);
            }
            let slot = (0..MAX_FILES).find(|&i| !files[i].used).ok_or(Error::TableFull)?;
            let mut f = EMPTY;
            f.used = true;
            f.name_len = name.len();
            f.name[..name.len()].copy_from_slice(name.as_bytes());
            files[slot] = f;
            Ok(())
        })
    }

    /// UPDATE: replace the content (append = false) or add to it (append = true).
    /// The new block is allocated BEFORE the old one is freed, so if the heap is
    /// full the old content stays safe.
    pub fn write(name: &str, text: &[u8], append: bool) -> Result<usize, Error> {
        without_interrupts(|| -> Result<usize, Error> {
            let files = FILES.get();
            let i = find(files, name).ok_or(Error::NotFound)?;
            if files[i].readonly && !is_root() { // 8
                return Err(Error::Denied);       // 8
            }                                    // 8
            let old_len = if append { files[i].len } else { 0 };
            let new_len = old_len + text.len();
            if new_len > FILE_MAX {
                return Err(Error::TooBig);
            }
            if new_len == 0 {
                // nothing to store: release the old content, keep the file empty
                if !files[i].data.is_null() {
                    allocator::free(files[i].data);
                }
                files[i].data = core::ptr::null_mut();
                files[i].len = 0;
                return Ok(0);
            }
            let new_ptr = allocator::alloc(new_len).ok_or(Error::NoMemory)?;
            unsafe {
                if old_len > 0 {
                    core::ptr::copy_nonoverlapping(files[i].data as *const u8, new_ptr, old_len);
                }
                core::ptr::copy_nonoverlapping(text.as_ptr(), new_ptr.add(old_len), text.len());
            }
            if !files[i].data.is_null() {
                allocator::free(files[i].data);
            }
            files[i].data = new_ptr;
            files[i].len = new_len;
            Ok(new_len)
        })
    }

    /// READ: copy the content into `out`, return how many bytes were copied.
    pub fn read(name: &str, out: &mut [u8; FILE_MAX]) -> Result<usize, Error> {
        without_interrupts(|| -> Result<usize, Error> {
            let files = FILES.get();
            let i = find(files, name).ok_or(Error::NotFound)?;
            let n = files[i].len;
            if n > 0 {
                unsafe { core::ptr::copy_nonoverlapping(files[i].data as *const u8, out.as_mut_ptr(), n) };
            }
            Ok(n)
        })
    }

    /// DELETE: give the content back to the heap and empty the table row.
    pub fn delete(name: &str) -> Result<(), Error> {
        without_interrupts(|| -> Result<(), Error> {
            let files = FILES.get();
            let i = find(files, name).ok_or(Error::NotFound)?;
            if files[i].readonly && !is_root() { // 8
                return Err(Error::Denied);       // 8
            }                                    // 8
            if !files[i].data.is_null() {
                allocator::free(files[i].data);
            }
            files[i] = EMPTY;
            Ok(())
        })
    }

    /// CHMOD: hanya root yang boleh mengubah mode file. // 8
    pub fn set_readonly(name: &str, ro: bool) -> Result<(), Error> {
        without_interrupts(|| -> Result<(), Error> {
            if !is_root() {
                return Err(Error::Denied);
            }
            let files = FILES.get();
            let i = find(files, name).ok_or(Error::NotFound)?;
            files[i].readonly = ro;
            Ok(())
        })
    }

    /// Which file keeps its content at heap address `addr`? (for 'meminfo')
    /// Copies the name into `name_out` and returns (name length, content length).
    pub fn file_at(addr: usize, name_out: &mut [u8; NAME_MAX]) -> Option<(usize, usize)> {
        without_interrupts(|| {
            let files = FILES.get();
            for i in 0..MAX_FILES {
                let f = files[i];
                if f.used && !f.data.is_null() && f.data as usize == addr {
                    name_out[..f.name_len].copy_from_slice(&f.name[..f.name_len]);
                    return Some((f.name_len, f.len));
                }
            }
            None
        })
    }

    // 8
    pub fn entry(i: usize, name_out: &mut [u8; NAME_MAX]) -> Option<(usize, usize, bool)> {
        without_interrupts(|| -> Option<(usize, usize, bool)> {
            let files = FILES.get();
            if i >= MAX_FILES || !files[i].used {
                return None;
            }
            let f = files[i];
            name_out[..f.name_len].copy_from_slice(&f.name[..f.name_len]);
            Some((f.name_len, f.len, f.readonly))
        })
    } 
}   

// ===========================================================================
// PART 6: the shell / CLI (requirement 1)
// ===========================================================================

// 8
fn prompt() {
    let root = is_root();
    set_color(if root { 0x0C } else { 0x0A });
    print!("{}@tetra{} ", USER.get().name(), if root { "#" } else { ">" });
    set_color(0x07);
}


fn cmd_help() {
    // Lines starting with '#' are group headers (printed in color).
    let lines: &[&str] = &[
        "#[1] Basics: boot + command line",
        "  help          show this list",
        "  clear         clear the screen",
        "  about         information about this OS",
        "  echo <text>   print the text back",
        "  uptime        time since boot (counted by the timer)",
        "#[2-3] Threads + preemptive scheduler",
        "  threads       show the thread table, states and CPU ticks",
        "  demo          2 threads that sleep/yield: shows the 5 states",
        "  preempt       3 threads that never yield: the timer switches them",
        "#[4] Mutex + race condition",
        "  synctest          race without mutex vs consistent with mutex",
        "  synctest broken   same, but the mutex is sabotaged: must say FAIL",
        "#[5] Deadlock + fix",
        "  deadlock          deadlock, then the fix (lock order)",
        "  deadlock broken   same, but the fix is skipped: must say FAIL",
        "#[6] Memory allocator",
        "  meminfo       heap usage + the id and owner of every block",
        "  alloc <n>     allocate n bytes from the heap",
        "  free <id>     free a block made with alloc",
        "  memtest       automatic allocator test incl. out of memory",
        "#[7] RAM disk file system",
        "  ls            list files",
        "  touch <f>     create an empty file",
        "  write <f> <t> replace the content of a file",
        "  append <f> <t> add text to the end of a file",
        "  cat <f>       show the content of a file",
        "  rm <f>        delete a file",
        "  vfstest       automatic CRUD test of the file system",
        "#[8] Protection + access rights",
        "  whoami        show the current user",
        "  su <u> [pw]   switch user: su guest / su root tetra",
        "  chmod <f> <m> ro|rw, root only (read-only files)",
        "  accesstest    automatic access-control test",
        "  exit          shut down and power off (any user), also: shutdown",
        "  reboot        restart (any user)",
        "#Movie journal (notes while watching)",
        "  movie [t] <w> <s> add a note: t = title, w = time, s = scene",
        "  lmovie [t]        show notes of a title",
    ];
    clear_console();
    println!("Commands, in the order of the requirements:");
    for line in lines.iter() {
        if let Some(header) = line.strip_prefix('#') {
            cprintln!(0x0B, "{}", header);
        } else {
            println!("{}", line);
        }
    }
    cprintln!(0x0E, "Tip: PgUp/PgDn (or Up/Down) scroll back, End = back to prompt.");
}

fn cmd_about() {
    for (i, line) in BANNER.iter().enumerate() {
        set_color(BANNER_COLORS[i]);
        for &b in line.iter() {
            print_raw(b);
        }
        println!();
    }
    set_color(0x07);
    println!("Tetra - a tiny OS written in Rust");
    println!("Features: VGA console, keyboard, CLI, threads, preemptive scheduler");
}

/// Shut the computer down, like "shutdown" on a real OS.
fn cmd_exit() {
    cprintln!(0x0E, "Shutting down Tetra...");

    // 1. stop every thread except the shell (the one running this command)
    let mut stopped = 0;
    without_interrupts(|| {
        for i in 1..MAX_THREADS {
            if matches!(state_of(i), State::New | State::Ready | State::Running | State::Waiting) {
                set_state(i, State::Terminated);
                stopped += 1;
            }
        }
    });
    println!("  [1/3] stopped {} running thread(s)", stopped);

    // 2. the RAM disk only lives in RAM, so everything in it is lost at power off
    let mut files = 0;
    for i in 0..vfs::MAX_FILES {
        let mut name = [0u8; vfs::NAME_MAX];
        if vfs::entry(i, &mut name).is_some() {
            files += 1;
        }
    }
    println!("  [2/3] RAM disk: {} file(s) will be erased (RAM is wiped at power off)", files);

    // 3. say how long we were running
    let t = ticks();
    println!("  [3/3] total uptime {}.{:02} s", t / TICK_HZ as u64, t % TICK_HZ as u64);
    println!();
    cprintln!(0x0A, "Goodbye! Powering off...");
    sleep(100); // wait 1 s so the messages can be read

    // Ask the emulator's power-management chip to switch the machine off.
    // (0x604 = newer QEMU, 0xB004 = older QEMU; value 0x2000 = "sleep state 5 = off")
    outw(0x604, 0x2000);
    outw(0xB004, 0x2000);

    // Still alive? Then we are not inside QEMU (or it ignored us): stop the CPU for good.
    println!();
    cprintln!(0x0E, "It is now safe to turn off the computer.");
    unsafe { asm!("cli", options(nomem, nostack)) };
    loop {
        halt();
    }
}

fn cmd_uptime() {
    let t = ticks();
    println!("up {}.{:02} s ({} ticks at {} Hz)", t / TICK_HZ as u64, t % TICK_HZ as u64, t, TICK_HZ);
}

/// Convert timer ticks into milliseconds (100 ticks per second = 10 ms per tick).
fn ms(ticks: u64) -> u64 {
    ticks * 1000 / TICK_HZ as u64
}

// --- the shell's stack (thread 0) --------------------------------------------
// The shell does not run on one of our 32 KB stacks: it keeps using the stack
// the bootloader gave to the kernel. The bootloader (crate 0.9) makes that stack
// 512 pages of 4 KB = 2 MB by default (kernel-stack-size in Cargo.toml changes it).
// We cannot scan 2 MB, so _start() zeroes a 64 KB window just below the stack
// pointer it starts with, and the peak is measured in that window like for the
// other threads.
const BOOT_STACK_SIZE: usize = 512 * 4096;
const BOOT_WINDOW: usize = 64 * 1024;
static BOOT_SP_TOP: Global<usize> = Global::new(0);

/// Called once at the very start of _start(), with the stack pointer at that moment.
fn boot_stack_init(sp: usize) {
    *BOOT_SP_TOP.get() = sp;
    // keep the 1 KB just below sp untouched: the code running this has its own frame there
    let lo = sp - BOOT_WINDOW;
    unsafe { core::ptr::write_bytes(lo as *mut u8, 0, BOOT_WINDOW - 1024) };
}

/// Peak depth of the shell's stack in bytes (measured inside the 64 KB window).
fn boot_stack_peak() -> usize {
    let top = *BOOT_SP_TOP.get();
    if top == 0 {
        return 0;
    }
    let lo = top - BOOT_WINDOW;
    let window = unsafe { core::slice::from_raw_parts(lo as *const u8, BOOT_WINDOW) };
    match window.iter().position(|&b| b != 0) {
        Some(first) => BOOT_WINDOW - first,
        None => 0,
    }
}

/// Peak stack use of thread `id` in bytes. A new thread gets a stack full of
/// zeros (see spawn); the stack grows downwards, so the lowest non-zero byte
/// shows how deep the thread has gone. (Slot 0 = the shell, which runs on the
/// boot stack, so it has no entry here.)
fn stack_peak(id: usize) -> usize {
    if id == 0 {
        return boot_stack_peak();
    }
    let stack = &STACKS.get()[id].0;
    match stack.iter().position(|&b| b != 0) {
        Some(first) => STACK_SIZE - first,
        None => 0,
    }
}

/// Heap bytes (rounded to whole blocks) that thread `id` holds through the
/// 'alloc' command. Files in the RAM disk are not counted here: they belong
/// to the file system, not to a thread (they show up in 'meminfo').
fn heap_held_by(id: usize) -> usize {
    let slots = ALLOCS.get();
    slots.iter().filter(|s| s.0 != 0 && s.2 == id).map(|s| allocator::block_size(s.1)).sum()
}

/// 'threads': every thread since boot (the last 12 finished ones + the live ones).
fn cmd_threads() {
    threads_table(0);
}

/// Same table, but only the shell and the threads created from id `first` on.
/// 'demo' and 'preempt' use it to show just their own threads.
fn cmd_threads_since(first: u32) {
    threads_table(first);
}

fn threads_table(from_tid: u32) {
    // copy everything we need in one go, so the numbers belong together
    let (threads, cur, run_since, now_c, hist) = without_interrupts(|| {
        let s = SCHED.get();
        let h = HISTORY.get();
        (s.threads, s.current, s.run_since, rdtsc(), HistoryTable { rows: h.rows, count: h.count })
    });
    let mut consumed = [false; MAX_HISTORY];

    // one row per thread NAME: (id, name, state, runs, cycles, peak stack, stack size, heap)
    let mut rows: [(u32, &str, &str, u32, u64, usize, usize, usize); MAX_HISTORY + MAX_THREADS] =
        [(0, "-", "", 0, 0, 0, 0, 0); MAX_HISTORY + MAX_THREADS];
    let mut n = 0;
    for (i, t) in threads.iter().enumerate() {
        if t.state == State::Free {
            continue;
        }
        // the running thread has used the CPU since the last switch too
        let mut cycles = t.cpu_tsc + if i == cur && t.state == State::Running { now_c - run_since } else { 0 };
        let (mut runs, mut peak) = (1u32, stack_peak(i));
        // earlier runs of the same name are added to this row
        if let Some(k) = (0..hist.count).find(|&k| !consumed[k] && hist.rows[k].name == t.name) {
            consumed[k] = true;
            runs += hist.rows[k].runs;
            cycles += hist.rows[k].cpu_tsc;
            peak = peak.max(hist.rows[k].peak_stack);
        }
        let size = if i == 0 { BOOT_STACK_SIZE } else { STACK_SIZE };
        rows[n] = (t.tid, t.name, t.state.name(), runs, cycles, peak, size, heap_held_by(i));
        n += 1;
    }
    // names whose slot was reused: shown with the id of their latest run
    for k in 0..hist.count {
        if !consumed[k] {
            let r = hist.rows[k];
            rows[n] = (r.last_tid, r.name, "TERMINATED", r.runs, r.cpu_tsc, r.peak_stack, STACK_SIZE, 0);
            n += 1;
        }
    }
    // oldest id first (insertion sort)
    for i in 1..n {
        let mut j = i;
        while j > 0 && rows[j - 1].0 > rows[j].0 {
            rows.swap(j - 1, j);
            j -= 1;
        }
    }

    println!("ID  NAME      STATE        RUNS     CPU TIME   STACK peak / size       HEAP");
    for r in rows[..n].iter().filter(|r| r.0 == 0 || r.0 >= from_tid) {
        let c = cycles_to_centi_ms(r.4);
        println!(
            "{:<3} {:<9} {:<12} {:>4} {:>6}.{:02} ms   {:>6} B / {:>7} B   {:>5} B",
            r.0, r.1, r.2, r.3, c / 100, c % 100, r.5, r.6, r.7
        );
    }

    println!("ID  NAME      STATE        RUNS     CPU TIME   STACK peak / size       HEAP");
    for r in rows[..n].iter().filter(|r| r.0 == 0 || r.0 >= from_tid) {
        let c = cycles_to_centi_ms(r.4);
        println!(
            "{:<3} {:<9} {:<12} {:>4} {:>6}.{:02} ms   {:>6} B / {:>7} B   {:>5} B",
            r.0, r.1, r.2, r.3, c / 100, c % 100, r.5, r.6, r.7
        );
    }
}

/// Forget threads that already finished, so old demo threads don't stay in the table.
fn reap_terminated() {
    without_interrupts(|| {
        for i in 1..MAX_THREADS {
            if SCHED.get().threads[i].state == State::Terminated {
                record_history(i);
                SCHED.get().threads[i] = EMPTY_THREAD;
            }
        }
    });
}

/// The shell thread waits here until every other thread has finished.
fn wait_for_threads() {
    while any_other_thread_alive() {
        sleep(2); // let the others run (the shell is thread 0)
    }
}

fn cmd_demo() {
    clear_console();
    reap_terminated();
    println!("Creating 2 kernel threads (counter, squares)...");
    SCHED.get().verbose = true;
    let first = *NEXT_TID.get(); // the table at the end shows only the threads made from here on

    if spawn("counter", worker_counter).is_none() || spawn("squares", worker_squares).is_none() {
        println!("No free thread slot!");
        SCHED.get().verbose = false;
        return;
    }

    wait_for_threads();
    SCHED.get().verbose = false;
    println!("All demo threads finished. Final table:");
    cmd_threads_since(first);
}

fn cmd_preempt() {
    clear_console();
    reap_terminated();
    println!("3 CPU-hungry threads. None of them ever yields or sleeps.");
    println!("A counts the prime numbers from 2 to {}", WORK_A);
    println!("B adds up the squares 2*2 + 3*3 + ... up to {}", WORK_B);
    println!("C finds the longest Collatz chain among 2..{}", WORK_C);
    println!("Time slice = {} ticks ({} ms). One line = one turn on the CPU:", TIME_SLICE_TICKS, TIME_SLICE_TICKS * 1000 / TICK_HZ);
    println!("A result line ends with (done in X of {} ms): X = CPU time of its last turn.", TIME_SLICE_TICKS * 1000 / TICK_HZ);

    let first = *NEXT_TID.get();
    let ok = spawn("A", hog_a).is_some() && spawn("B", hog_b).is_some() && spawn("C", hog_c).is_some();
    if !ok {
        println!("No free thread slot!");
        return;
    }

    wait_for_threads();
    println!("All threads finished. Final table (CPU TIME = fair share, STACK = memory):");
    cmd_threads_since(first);
}

// --- memory commands (requirement 6) ----------------------------------------

const MAX_ALLOCS: usize = 16;
// (address, size, owner thread) of every block the user allocated with 'alloc'.
// address 0 = empty slot. The slot number is the id that 'free <id>' expects.
static ALLOCS: Global<[(usize, usize, usize); MAX_ALLOCS]> = Global::new([(0, 0, 0); MAX_ALLOCS]);

fn print_meminfo() {
    let s = allocator::stats();
    println!("  Heap {} B | used {} B | free {} B", s.total, s.used, s.free);
    println!("  Blocks {} | largest free {} B | refused (OOM) {}", s.blocks, s.largest_free, s.failed);
}

/// 'meminfo': the summary plus a list of every used block, so the ids that
/// 'free' needs are visible (no more guessing).
fn cmd_meminfo() {
    let s = allocator::stats();
    println!("Heap memory");
    println!("  Total          {:>7} B", s.total);
    println!("  Used           {:>7} B", s.used);
    println!("  Free           {:>7} B", s.free);
    println!("  Largest free   {:>7} B", s.largest_free);
    println!("  Blocks         {:>7}", s.blocks);
    println!("  Refused (OOM)  {:>7}", s.failed);
    println!();
    println!("Blocks in use");
    println!("  ID   BLOCK REQUESTED     HELD BY");
    let slots = ALLOCS.get();
    let mut n = 0;
    let mut any = false;
    while let Some((addr, block)) = allocator::nth_used_block(n) {
        n += 1;
        any = true;
        if let Some(id) = (0..MAX_ALLOCS).find(|&i| slots[i].0 == addr) {
            let (_, req, owner) = slots[id];
            let name = without_interrupts(|| SCHED.get().threads[owner].name);
            println!("  {:<4} {:>5} B   {:>5} B   {}, alloc command", id, block, req, name);
        } else {
            let mut fname = [0u8; vfs::NAME_MAX];
            match vfs::file_at(addr, &mut fname) {
                Some((nl, len)) => {
                    let s = core::str::from_utf8(&fname[..nl]).unwrap_or("?");
                    println!("  -    {:>5} B   {:>5} B   file {}", block, len, s);
                }
                None => println!("  -    {:>5} B       - B   kernel", block),
            }
        }
    }
    if !any {
        println!("  (no block in use)");
    }
}

fn cmd_alloc(arg: &str) {
    let size = match arg.parse::<usize>() {
        Ok(n) => n,
        Err(_) => {
            println!("Usage: alloc <size in bytes>");
            return;
        }
    };
    let slots = ALLOCS.get();
    let slot = match slots.iter().position(|s| s.0 == 0) {
        Some(i) => i,
        None => {
            println!("Allocation table full (max {}). Use 'free <id>'.", MAX_ALLOCS);
            return;
        }
    };
    match allocator::alloc(size) {
        Some(ptr) => {
            unsafe { core::ptr::write_bytes(ptr, 0xAA, size) }; // prove the memory is usable
            let owner = without_interrupts(|| SCHED.get().current);
            slots[slot] = (ptr as usize, size, owner);
            println!("Allocated id={} ({} bytes). 'meminfo' lists every id.", slot, size);
        }
        None => cprintln!(0x0C, "Out of memory: cannot allocate {} bytes. Kernel still fine.", size),
    }
    print_meminfo();
}

fn cmd_free(arg: &str) {
    let id = match arg.parse::<usize>() {
        Ok(n) if n < MAX_ALLOCS => n,
        _ => {
            println!("Usage: free <id>   (id from 'alloc')");
            return;
        }
    };
    let slots = ALLOCS.get();
    let (addr, size, _owner) = slots[id];
    if addr == 0 {
        println!("Slot {} is empty.", id);
        return;
    }
    if allocator::free(addr as *mut u8) {
        slots[id] = (0, 0, 0);
        println!("Freed id={} ({} bytes)", id, size);
    } else {
        println!("Free failed.");
    }
    print_meminfo();
}

fn cmd_memtest() {
    clear_console();
    println!("== Memory allocator test ==");
    println!("1. Fresh heap:");
    print_meminfo();

    let a = allocator::alloc(1000);
    let b = allocator::alloc(2000);
    let c = allocator::alloc(3000);
    println!("2. After alloc 1000 + 2000 + 3000:");
    print_meminfo();

    if let Some(p) = b {
        allocator::free(p);
    }
    println!("3. After freeing the 2000 block (a hole in the middle):");
    print_meminfo();

    if let Some(p) = a {
        allocator::free(p);
    }
    if let Some(p) = c {
        allocator::free(p);
    }
    println!("4. After freeing everything (blocks merge back):");
    print_meminfo();

    println!("5. Asking for more than the whole heap:");
    match allocator::alloc(allocator::HEAP_SIZE + 1) {
        Some(_) => println!("  unexpected: it succeeded?"),
        None => cprintln!(0x0A, "  Refused safely (out of memory). Kernel still running."),
    }
}

// --- file system commands (requirement 7) -----------------------------------

fn vfs_err(e: vfs::Error) {
    cprintln!(0x0C, "Error: {}", e.text());
}

fn print_file(name: &str) {
    let mut buf = [0u8; vfs::FILE_MAX];
    match vfs::read(name, &mut buf) {
        Ok(0) => println!("(empty file)"),
        Ok(n) => {
            for &b in &buf[..n] {
                print_raw(b);
            }
            println!();
        }
        Err(e) => vfs_err(e),
    }
}

// 8
fn cmd_ls() {
    let mut count = 0;
    let mut total = 0;
    println!("NAME             SIZE   MODE");
    for i in 0..vfs::MAX_FILES {
        let mut name = [0u8; vfs::NAME_MAX];
        if let Some((nl, size, ro)) = vfs::entry(i, &mut name) {
            println!(
                "{:<16} {:<6} {}",
                core::str::from_utf8(&name[..nl]).unwrap_or("?"),
                size,
                if ro { "ro" } else { "rw" }
            );
            count += 1;
            total += size;
        }
    }
    println!("{} file(s), {} bytes (max {} files)", count, total, vfs::MAX_FILES);
}

fn cmd_touch(name: &str) {
    if name.is_empty() {
        println!("Usage: touch <name>");
        return;
    }
    match vfs::create(name) {
        Ok(()) => println!("Created '{}'", name),
        Err(e) => vfs_err(e),
    }
}

fn cmd_write(rest: &str, append: bool) {
    let (name, text) = match rest.split_once(' ') {
        Some((n, t)) => (n, t.trim()),
        None => (rest, ""),
    };
    if name.is_empty() {
        println!("Usage: write <name> <text>   or   append <name> <text>");
        return;
    }
    match vfs::write(name, text.as_bytes(), append) {
        Ok(n) => println!("'{}' now has {} bytes", name, n),
        Err(e) => vfs_err(e),
    }
}

fn cmd_cat(name: &str) {
    if name.is_empty() {
        println!("Usage: cat <name>");
        return;
    }
    print_file(name);
}

fn cmd_rm(name: &str) {
    if name.is_empty() {
        println!("Usage: rm <name>");
        return;
    }
    match vfs::delete(name) {
        Ok(()) => println!("Deleted '{}'", name),
        Err(e) => vfs_err(e),
    }
}

fn cmd_vfstest() {
    clear_console();
    println!("== File system CRUD test ==");
    let _ = vfs::delete("demo.txt"); // start clean if an old demo file exists

    println!("1. CREATE demo.txt");
    match vfs::create("demo.txt") {
        Ok(()) => println!("   ok"),
        Err(e) => vfs_err(e),
    }
    println!("2. WRITE 'hello tetra os'");
    let _ = vfs::write("demo.txt", b"hello tetra os", false);
    println!("3. READ:");
    print_file("demo.txt");
    println!("4. UPDATE: append ' - updated'");
    let _ = vfs::write("demo.txt", b" - updated", true);
    println!("5. READ again:");
    print_file("demo.txt");
    println!("6. The content lives in the heap:");
    print_meminfo();
    println!("7. DELETE demo.txt");
    match vfs::delete("demo.txt") {
        Ok(()) => println!("   ok"),
        Err(e) => vfs_err(e),
    }
    println!("8. READ the deleted file:");
    print_file("demo.txt");
    println!("9. Heap after delete (memory returned):");
    print_meminfo();
}

// --- jurnal film: movie / lmovie ---------------------------------------------

const MOVIE_FILE: &str = "movie.txt";

/// Waktu valid: angka dipisah ':' , contoh 11:20, 5:07, 01:45:30
fn valid_time(t: &str) -> bool {
    let b = t.as_bytes();
    if b.len() < 3 || !b[0].is_ascii_digit() || !b[b.len() - 1].is_ascii_digit() {
        return false;
    }
    let mut colons = 0;
    for i in 0..b.len() {
        if b[i] == b':' {
            colons += 1;
            if b[i - 1] == b':' {
                return false; // "::" tidak boleh
            }
        } else if !b[i].is_ascii_digit() {
            return false;
        }
    }
    colons == 1 || colons == 2
}

/// movie [judul] <waktu> <adegan>  -> tambah satu baris catatan baru
fn cmd_movie(rest: &str) {
    // kata pertama berformat waktu? berarti tanpa judul -> pakai movie.txt
    let (first, after) = match rest.split_once(' ') {
        Some((f, a)) => (f, a.trim()),
        None => (rest, ""),
    };
    let (file, args) = if valid_time(first) { (MOVIE_FILE, rest) } else { (first, after) };

    let (time, scene) = match args.split_once(' ') {
        Some((t, s)) => (t, s.trim()),
        None => (args, ""),
    };
    if !valid_time(time) || scene.is_empty() {
        println!("Usage: movie [title] <time> <scene>   e.g. movie inception 11:20 Adegan berantem");
        return;
    }

    // susun satu baris: "<waktu> <adegan>\n"
    let mut line = [0u8; 140];
    let mut n = 0;
    for &b in time.as_bytes().iter().chain(b" ").chain(scene.as_bytes()).chain(b"\n") {
        if n < line.len() {
            line[n] = b;
            n += 1;
        }
    }

    // baca isi berkas: sekaligus cek apakah berkasnya ada
    let mut tmp = [0u8; vfs::FILE_MAX];
    let needs_nl = match vfs::read(file, &mut tmp) {
        Ok(len) if len > 0 => tmp[len - 1] != b'\n',
        Ok(_) => false,
        // movie.txt (tanpa judul) tetap dibuat otomatis
        Err(vfs::Error::NotFound) if file == MOVIE_FILE => {
            if let Err(e) = vfs::create(file) {
                vfs_err(e);
                return;
            }
            false
        }
        // berkas berjudul harus dibuat dulu dengan touch
        Err(vfs::Error::NotFound) => {
            cprintln!(0x0C, "Error: no note file '{}'. Create it first: touch {}", file, file);
            return;
        }
        Err(e) => {
            vfs_err(e);
            return;
        }
    };
    if needs_nl {
        let _ = vfs::write(file, b"\n", true);
    }

    match vfs::write(file, &line[..n], true) {
        Ok(total) => println!("Noted in '{}': {} {}  ({} bytes)", file, time, scene, total),
        Err(e) => vfs_err(e),
    }
}

/// lmovie [judul] -> tampilkan semua catatan
fn cmd_lmovie(name: &str) {
    let file = if name.is_empty() { MOVIE_FILE } else { name };
    let mut buf = [0u8; vfs::FILE_MAX];
    match vfs::read(file, &mut buf) {
        Ok(0) | Err(vfs::Error::NotFound) => {
            println!("(no notes in '{}' yet. Try: movie [title] 00:10 opening scene)", file);
        }
        Ok(n) => {
            for &b in &buf[..n] {
                print_raw(b);
            }
            if buf[n - 1] != b'\n' {
                println!();
            }
        }
        Err(e) => vfs_err(e),
    }
}

// --- jurnal film: movie / lmovie ---------------------------------------------

const MOVIE_FILE: &str = "movie.txt";

/// Waktu valid: angka dipisah ':' , contoh 11:20, 5:07, 01:45:30
fn valid_time(t: &str) -> bool {
    let b = t.as_bytes();
    if b.len() < 3 || !b[0].is_ascii_digit() || !b[b.len() - 1].is_ascii_digit() {
        return false;
    }
    let mut colons = 0;
    for i in 0..b.len() {
        if b[i] == b':' {
            colons += 1;
            if b[i - 1] == b':' {
                return false; // "::" tidak boleh
            }
        } else if !b[i].is_ascii_digit() {
            return false;
        }
    }
    colons == 1 || colons == 2
}

/// movie [judul] <waktu> <adegan>  -> tambah satu baris catatan baru
fn cmd_movie(rest: &str) {
    // kata pertama berformat waktu? berarti tanpa judul -> pakai movie.txt
    let (first, after) = match rest.split_once(' ') {
        Some((f, a)) => (f, a.trim()),
        None => (rest, ""),
    };
    let (file, args) = if valid_time(first) { (MOVIE_FILE, rest) } else { (first, after) };

    let (time, scene) = match args.split_once(' ') {
        Some((t, s)) => (t, s.trim()),
        None => (args, ""),
    };
    if !valid_time(time) || scene.is_empty() {
        println!("Usage: movie [title] <time> <scene>   e.g. movie inception 11:20 Adegan berantem");
        return;
    }

    // susun satu baris: "<waktu> <adegan>\n"
    let mut line = [0u8; 140];
    let mut n = 0;
    for &b in time.as_bytes().iter().chain(b" ").chain(scene.as_bytes()).chain(b"\n") {
        if n < line.len() {
            line[n] = b;
            n += 1;
        }
    }

    // baca isi berkas: sekaligus cek apakah berkasnya ada
    let mut tmp = [0u8; vfs::FILE_MAX];
    let needs_nl = match vfs::read(file, &mut tmp) {
        Ok(len) if len > 0 => tmp[len - 1] != b'\n',
        Ok(_) => false,
        // movie.txt (tanpa judul) tetap dibuat otomatis
        Err(vfs::Error::NotFound) if file == MOVIE_FILE => {
            if let Err(e) = vfs::create(file) {
                vfs_err(e);
                return;
            }
            false
        }
        // berkas berjudul harus dibuat dulu dengan touch
        Err(vfs::Error::NotFound) => {
            cprintln!(0x0C, "Error: no note file '{}'. Create it first: touch {}", file, file);
            return;
        }
        Err(e) => {
            vfs_err(e);
            return;
        }
    };
    if needs_nl {
        let _ = vfs::write(file, b"\n", true);
    }

    match vfs::write(file, &line[..n], true) {
        Ok(total) => println!("Noted in '{}': {} {}  ({} bytes)", file, time, scene, total),
        Err(e) => vfs_err(e),
    }
}

/// lmovie [judul] -> tampilkan semua catatan
fn cmd_lmovie(name: &str) {
    let file = if name.is_empty() { MOVIE_FILE } else { name };
    let mut buf = [0u8; vfs::FILE_MAX];
    match vfs::read(file, &mut buf) {
        Ok(0) | Err(vfs::Error::NotFound) => {
            println!("(no notes in '{}' yet. Try: movie [title] 00:10 opening scene)", file);
        }
        Ok(n) => {
            for &b in &buf[..n] {
                print_raw(b);
            }
            if buf[n - 1] != b'\n' {
                println!();
            }
        }
        Err(e) => vfs_err(e),
    }
}

// protection commands (requirement 8) 
fn cmd_whoami() {
    println!("{}", USER.get().name());
}

fn cmd_su(rest: &str) {
    let (who, pass) = match rest.split_once(' ') {
        Some((w, p)) => (w, p.trim()),
        None => (rest, ""),
    };
    match who {
        "guest" => {
            *USER.get() = User::Guest;
            println!("Now guest.");
        }
        "root" => {
            if pass == ROOT_PASSWORD {
                *USER.get() = User::Root;
                println!("Now root.");
            } else {
                cprintln!(0x0C, "su: wrong password");
            }
        }
        _ => println!("Usage: su guest   or   su root <password>"),
    }
}

fn cmd_chmod(rest: &str) {
    let (name, mode) = match rest.split_once(' ') {
        Some((n, m)) => (n, m.trim()),
        None => (rest, ""),
    };
    let ro = match mode {
        "ro" => true,
        "rw" => false,
        _ => {
            println!("Usage: chmod <name> ro|rw   (root only)");
            return;
        }
    };
    match vfs::set_readonly(name, ro) {
        Ok(()) => println!("'{}' is now {}", name, mode),
        Err(e) => vfs_err(e),
    }
}

/// Cetak hasil satu percobaan akses di baris yang sama dengan langkahnya.
fn show_result(r: Result<(), vfs::Error>) {
    match r {
        Ok(()) => cprintln!(0x0A, " -> ALLOWED"),
        Err(e) => cprintln!(0x0C, " -> DENIED ({})", e.text()),
    }
}

fn cmd_accesstest() {
    clear_console();
    println!("== Access control test ==");
    let before = *USER.get(); // user semula, dikembalikan di akhir

    *USER.get() = User::Root; // bersihkan sisa test sebelumnya
    let _ = vfs::delete("secret.txt");

    *USER.get() = User::Guest;
    print!("1. guest: create + write secret.txt");
    let _ = vfs::create("secret.txt");
    show_result(vfs::write("secret.txt", b"top secret", false).map(|_| ()));

    *USER.get() = User::Root;
    print!("2. root : chmod secret.txt ro");
    show_result(vfs::set_readonly("secret.txt", true));

    *USER.get() = User::Guest;
    println!("3. guest: read secret.txt");
    print_file("secret.txt");
    print!("4. guest: write secret.txt");
    show_result(vfs::write("secret.txt", b"hacked", false).map(|_| ()));
    print!("5. guest: rm secret.txt");
    show_result(vfs::delete("secret.txt"));
    print!("6. guest: chmod secret.txt rw");
    show_result(vfs::set_readonly("secret.txt", false));

    *USER.get() = User::Root;
    print!("7. root : write secret.txt");
    show_result(vfs::write("secret.txt", b"edited by root", false).map(|_| ()));
    print!("8. root : rm secret.txt");
    show_result(vfs::delete("secret.txt"));

    *USER.get() = before;
}

fn run_command(line: &str) {
    let line = line.trim();
    if line.is_empty() {
        return;
    }
    let (cmd, rest) = match line.split_once(' ') {
        Some((c, r)) => (c, r.trim()),
        None => (line, ""),
    };

        match cmd {
        "help" => cmd_help(),
        "clear" => clear_console(),
        "about" => cmd_about(),
        "echo" => println!("{}", rest),
        "uptime" => cmd_uptime(),
        "threads" => cmd_threads(),
        "demo" => cmd_demo(),
        "preempt" => cmd_preempt(),
        "meminfo" => cmd_meminfo(),
        "alloc" => cmd_alloc(rest),
        "free" => cmd_free(rest),
        "memtest" => cmd_memtest(),
        "ls" => cmd_ls(),
        "touch" => cmd_touch(rest),
        "write" => cmd_write(rest, false),
        "append" => cmd_write(rest, true),
        "cat" => cmd_cat(rest),
        "rm" => cmd_rm(rest),
        "vfstest" => cmd_vfstest(),
        "whoami" => cmd_whoami(),
        "su" => cmd_su(rest),
        "chmod" => cmd_chmod(rest),
        "accesstest" => cmd_accesstest(),
        "synctest" => cmd_synctest(rest),
        "deadlock" => cmd_deadlock(rest),
        "exit" | "shutdown" => cmd_exit(),
        "movie" => cmd_movie(rest),
        "lmovie" => cmd_lmovie(rest),
        "reboot" => reboot(),
        _ => cprintln!(0x0C, "Unknown command: '{}'. Type 'help'.", cmd),
    }
}

fn shell() -> ! {
    clear_console();
    println!("Welcome to Tetra. Type 'help' for the list of commands.");
    println!();

    let mut buf = [0u8; 128]; // the line being typed
    let mut buf = [0u8; 128]; // the line being typed
    let mut len = 0;
    prompt();

    loop {
        match read_char() {
            b'\n' => {
                println!();
                let line = core::str::from_utf8(&buf[..len]).unwrap_or("");
                run_command(line);
                len = 0;
                prompt();
            }
            8 => {
                if len > 0 {
                    len -= 1;
                    print_raw(8); // erase on screen
                }
            }
            c if len < buf.len() => {
                buf[len] = c;
                len += 1;
                print!("{}", c as char);
            }
            _ => {}
        }
    }
}

// ===========================================================================
// Kernel entry point + panic handler
// ===========================================================================

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let sp: usize;
    unsafe { asm!("mov {}, rsp", out(reg) sp, options(nomem, nostack)) };
    boot_stack_init(sp);
    sched_init();
    idt_init(); // tell the CPU where the interrupt handlers are
    pic_init(); // move the hardware interrupt numbers
    pit_init(TICK_HZ); // start the timer
    enable_interrupts(); // from now on the timer can switch threads
    calibrate_tsc(); // 0.1 s: learn how many CPU cycles make one millisecond
    boot_screen();
    shell()
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    unsafe { asm!("cli", options(nostack)) };
    set_color(0x4F); // white on red
    println!();
    println!(" KERNEL PANIC: {} ", info);
    loop {
        halt();
    }
}