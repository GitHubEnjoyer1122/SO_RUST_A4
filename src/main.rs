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
/// so we wrap the value in this box. It is only safe because the kernel runs
/// one thing at a time (no interrupts yet). Revisit this when you add
/// timer interrupts for the preemptive scheduler (requirement 3).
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

/// There is no clock or setTimeout yet, so "waiting" means looping.
fn busy_wait(loops: u64) {
    for _ in 0..loops {
        core::hint::spin_loop();
    }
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

struct Console {
    row: usize,
    col: usize,
    color: u8,
}

impl Console {
    const fn new() -> Self {
        Console { row: 0, col: 0, color: 0x07 } // light gray on black
    }

    fn write_byte(&mut self, byte: u8) {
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

fn _print(args: fmt::Arguments) {
    let _ = CONSOLE.get().write_fmt(args);
}

/// Change the color used by the next print!/println! (same color byte as before).
fn set_color(color: u8) {
    CONSOLE.get().color = color;
}

/// Wipe the screen and put the cursor back at the top-left corner.
fn clear_console() {
    let c = CONSOLE.get();
    clear(0x07);
    c.row = 0;
    c.col = 0;
    c.update_cursor();
}

macro_rules! print {
    ($($arg:tt)*) => (_print(format_args!($($arg)*)));
}

macro_rules! println {
    () => (print!("\n"));
    ($($arg:tt)*) => (print!("{}\n", format_args!($($arg)*)));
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
        core::hint::spin_loop();
    }
}

// ===========================================================================
// PART 3: threads (requirement 2)
// ===========================================================================
// A thread = its own stack + a saved stack pointer + a state label.
// The "thread table" below is simply an array of these records.

const MAX_THREADS: usize = 4;
const STACK_SIZE: usize = 16 * 1024;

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
    sp: u64,      // saved stack pointer while the thread is NOT running
    wake_at: u64, // used when state == Waiting
    entry: fn(),  // the function this thread runs
}

fn nothing() {}

const EMPTY_THREAD: Thread = Thread {
    name: "-",
    state: State::Free,
    sp: 0,
    wake_at: 0,
    entry: nothing,
};

/// Each thread needs its own stack. `align(16)` is a CPU requirement.
#[repr(align(16))]
struct Stack([u8; STACK_SIZE]);

static STACKS: Global<[Stack; MAX_THREADS]> =
    Global::new([const { Stack([0; STACK_SIZE]) }; MAX_THREADS]);

struct Scheduler {
    threads: [Thread; MAX_THREADS],
    current: usize, // index of the thread that is running right now
    tick: u64,      // "clock" that goes up by one on every schedule() call
    verbose: bool,  // print every state change? (the demo turns this\ on)
}

static SCHED: Global<Scheduler> = Global::new(Scheduler {
    threads: [EMPTY_THREAD; MAX_THREADS],
    current: 0,
    tick: 0,
    verbose: false,
});

// The context switch, written in assembly because Rust cannot express
// "swap the stack pointer". It saves the registers a function must preserve,
// stores the old stack pointer, loads the new one, restores registers and
// `ret`urns - which lands in the *other* thread, exactly where it left off.
global_asm!(
    r#"
    .global switch_context
    switch_context:
        push rbp
        push rbx
        push r12
        push r13
        push r14
        push r15
        mov [rdi], rsp
        mov rsp, rsi
        pop r15
        pop r14
        pop r13
        pop r12
        pop rbx
        pop rbp
        ret
    "#
);

unsafe extern "C" {
    /// `old_sp` = where to save the current stack pointer, `new_sp` = stack to switch to.
    fn switch_context(old_sp: *mut u64, new_sp: u64);
}

/// Thread 0 is "the shell": the code that is already running when the kernel starts.
fn sched_init() {
    let s = SCHED.get();
    s.threads[0] = Thread { name: "shell", state: State::Running, sp: 0, wake_at: 0, entry: nothing };
    s.current = 0;
}

/// Change a thread's state. In verbose mode, print the change (not for the shell,
/// otherwise the screen would be flooded).
fn set_state(id: usize, new: State) {
    let s = SCHED.get();
    let old = s.threads[id].state;
    s.threads[id].state = new;
    if s.verbose && id != 0 {
        set_color(0x0E); // yellow
        println!("  [sched] {:<8} {} -> {}", s.threads[id].name, old.name(), new.name());
        set_color(0x07);
        busy_wait(2_000_000); // slow down so a human can read it
    }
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

/// Create a thread: pick a free slot, prepare a fake "saved" stack so the first
/// switch into it starts `thread_start`, then move New -> Ready.
fn spawn(name: &'static str, entry: fn()) -> Option<usize> {
    let s = SCHED.get();
    let id = (1..MAX_THREADS)
        .find(|&i| matches!(s.threads[i].state, State::Free | State::Terminated))?;

    let stack_top = STACKS.get()[id].0.as_ptr() as u64 + STACK_SIZE as u64;
    let sp = stack_top - 64; // 6 registers + return address + 1 spare slot
    unsafe {
        let slots = sp as *mut u64;
        for i in 0..6 {
            slots.add(i).write(0); // r15 r14 r13 r12 rbx rbp start at 0
        }
        slots.add(6).write(thread_start as *const () as usize as u64); // `ret` jumps here
        slots.add(7).write(0); // fake return address for thread_start
    }

    s.threads[id] = Thread { name, state: State::New, sp, wake_at: 0, entry };
    if s.verbose {
        set_color(0x0E);
        println!("  [sched] {:<8} created ({})", name, State::New.name());
        set_color(0x07);
    }
    set_state(id, State::Ready);
    Some(id)
}

/// The scheduler: pick the next Ready thread (round robin = take turns in order)
/// and switch to it. The caller must already have changed its own state.
fn schedule() {
    let (old_sp, new_sp) = loop {
        let s = SCHED.get();
        s.tick += 1;

        // wake up sleepers whose time has come
        for i in 0..MAX_THREADS {
            if s.threads[i].state == State::Waiting && s.tick >= s.threads[i].wake_at {
                set_state(i, State::Ready);
            }
        }

        // round robin: look at the threads after the current one, wrapping around;
        // the current thread itself is checked last
        let cur = s.current;
        let next = (1..=MAX_THREADS)
            .map(|off| (cur + off) % MAX_THREADS)
            .find(|&i| s.threads[i].state == State::Ready);

        match next {
            Some(n) if n == cur => {
                set_state(cur, State::Running); // nobody else wants the CPU
                return;
            }
            Some(n) => {
                set_state(n, State::Running);
                let s = SCHED.get();
                s.current = n;
                break (&mut s.threads[cur].sp as *mut u64, s.threads[n].sp);
            }
            None => busy_wait(100_000), // everyone sleeps: idle until someone wakes
        }
    };
    // No reference into SCHED is alive here, which is what we need before switching.
    unsafe { switch_context(old_sp, new_sp) };
}

/// Give up the CPU voluntarily (Running -> Ready) and let someone else run.
fn yield_now() {
    let cur = SCHED.get().current;
    set_state(cur, State::Ready);
    schedule();
}

/// Sleep for `ticks` scheduler rounds (Running -> Waiting -> Ready -> Running).
fn sleep(ticks: u64) {
    let cur = SCHED.get().current;
    SCHED.get().threads[cur].wake_at = SCHED.get().tick + ticks;
    set_state(cur, State::Waiting);
    schedule();
}

/// Finish the current thread for good.
fn exit_current() -> ! {
    let cur = SCHED.get().current;
    set_state(cur, State::Terminated);
    schedule();
    loop {
        core::hint::spin_loop(); // never reached: a terminated thread is never picked again
    }
}

// --- the two demo threads: different jobs ----------------------------------

/// Thread A: counts in steps of 10, yielding after every step.
fn worker_counter() {
    for i in 1..=3u32 {
        println!("    [counter] step {}/3 -> count = {}", i, i * 10);
        yield_now();
    }
}

/// Thread B: adds up squares, and goes to sleep (Waiting) once in the middle.
fn worker_squares() {
    let mut sum = 0u32;
    for i in 1..=3u32 {
        sum += i * i;
        println!("    [squares] {}^2 added -> sum = {}", i, sum);
        if i == 2 {
            println!("    [squares] going to sleep for 3 rounds");
            sleep(3);
        } else {
            yield_now();
        }
    }
}

fn any_demo_thread_alive() -> bool {
    let s = SCHED.get();
    (1..MAX_THREADS).any(|i| matches!(s.threads[i].state, State::New | State::Ready | State::Running | State::Waiting))
}

// ===========================================================================
// PART 4: boot screen (your original code)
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
        busy_wait(1_000_000);
    }
}

// ASCII art banner ("JABAR OS"). Raw byte strings so backslashes need no escaping.
static BANNER: [&[u8]; 5] = [
    br"     _   _    ____    _    ____     ___  ____  ",
    br"    | | / \  | __ )  / \  |  _ \   / _ \/ ___| ",
    br" _  | |/ _ \ |  _ \ / _ \ | |_) | | | | \___ \ ",
    br"| |_| / ___ \| |_) / ___ \|  _ <  | |_| |___) |",
    br" \___/_/   \_\____/_/   \_\_| \_\  \___/|____/ ",
];
static BANNER_COLORS: [u8; 5] = [0x0F, 0x0B, 0x0B, 0x03, 0x03];

fn boot_screen() {
    clear(0x00);
    draw_frame(0x09);

    for (i, line) in BANNER.iter().enumerate() {
        print_centered(3 + i, line, BANNER_COLORS[i]);
    }
    print_centered(9, b"JABAR OS - a tiny operating system in Rust", 0x0E);

    status(12, b"VGA text mode ready");
    status(13, b"PS/2 keyboard driver ready");
    status(14, b"Thread manager ready");

    loading_bar(18);

    print_centered(21, b"Welcome to JABAR OS!", 0x0F);
    print_centered(22, b"Press any key to open the shell", 0x07);

    read_char();
}

// ===========================================================================
// PART 5: the shell / CLI (requirement 1)
// ===========================================================================

fn prompt() {
    set_color(0x0A); // light green
    print!("jabar> ");
    set_color(0x07);
}

fn cmd_help() {
    println!("Commands:");
    println!("  help          show this list");
    println!("  clear         clear the screen");
    println!("  about         information about this OS");
    println!("  echo <text>   print the text back");
    println!("  threads       show the thread table and states");
    println!("  demo          run 2 kernel threads and show state changes");
    println!("  reboot        restart the computer");
}

fn cmd_about() {
    for (i, line) in BANNER.iter().enumerate() {
        set_color(BANNER_COLORS[i]);
        for &b in line.iter() {
            CONSOLE.get().write_byte(b);
        }
        println!();
    }
    set_color(0x07);
    println!("JABAR OS - a tiny OS written in Rust");
    println!("Features: VGA console, PS/2 keyboard, CLI, kernel threads");
}

fn cmd_threads() {
    let s = SCHED.get();
    println!("ID  NAME      STATE");
    for i in 0..MAX_THREADS {
        let t = &s.threads[i];
        if t.state != State::Free {
            println!("{:<3} {:<9} {}", i, t.name, t.state.name());
        }
    }
}

fn cmd_demo() {
    clear_console();
    println!("Creating 2 kernel threads (counter, squares)...");
    SCHED.get().verbose = true;

    if spawn("counter", worker_counter).is_none() || spawn("squares", worker_squares).is_none() {
        println!("No free thread slot!");
        SCHED.get().verbose = false;
        return;
    }

    // The shell is thread 0. It keeps handing the CPU to the others
    // until all of them have finished.
    while any_demo_thread_alive() {
        yield_now();
    }

    SCHED.get().verbose = false;
    println!("All demo threads finished. Type 'threads' to see their final states.");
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
        "threads" => cmd_threads(),
        "demo" => cmd_demo(),
        "reboot" => reboot(),
        _ => {
            set_color(0x0C); // light red
            println!("Unknown command: '{}'. Type 'help'.", cmd);
            set_color(0x07);
        }
    }
}

fn shell() -> ! {
    clear_console();
    println!("Welcome to JABAR OS. Type 'help' for the list of commands.");
    println!();

    let mut buf = [0u8; 64]; // the line being typed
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
                    CONSOLE.get().write_byte(8); // erase on screen
                    CONSOLE.get().update_cursor();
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
    sched_init();
    boot_screen();
    shell()
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    set_color(0x4F); // white on red
    println!();
    println!(" KERNEL PANIC: {} ", info);
    loop {
        core::hint::spin_loop();
    }
}