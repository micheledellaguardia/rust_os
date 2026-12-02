//! A minimal interactive shell that runs as a scheduled task.
//!
//! Input comes from the PS/2 keyboard ring buffer (see [`crate::keyboard`]) and
//! output goes to both the framebuffer console and the serial port via the
//! `print!`/`println!` macros. The task only yields the CPU through `hlt` while
//! waiting for a key, so the rest of the system keeps running.

use alloc::string::String;
use alloc::vec::Vec;

use crate::{keyboard, memory, print, println, process};

const MAX_LINE: usize = 128;

pub fn run() -> ! {
    println!("[task] shell: entered");
    println!("Type 'help' for a list of commands.");

    let mut cwd = String::from("/");
    let mut line: Vec<u8> = Vec::new();
    loop {
        print!("{}> ", cwd);
        line.clear();

        loop {
            match wait_for_key() {
                b'\n' => {
                    println!();
                    break;
                }
                0x08 => {
                    if line.pop().is_some() {
                        // Move back, overwrite with a space, move back again.
                        print!("\x08 \x08");
                    }
                }
                byte if (byte.is_ascii_graphic() || byte == b' ') && line.len() < MAX_LINE => {
                    line.push(byte);
                    print!("{}", byte as char);
                }
                _ => {}
            }
        }

        execute(&line, &mut cwd);
    }
}

/// Blocks (halting the CPU) until a decoded key is available from keyboard or serial.
fn wait_for_key() -> u8 {
    loop {
        if let Some(byte) = keyboard::read_char() {
            return byte;
        }
        if let Some(byte) = crate::serial::read_byte() {
            if byte == b'\r' {
                return b'\n';
            }
            return byte;
        }
        x86_64::instructions::hlt();
    }
}

fn resolve_path(cwd: &str, arg: &str) -> String {
    let raw = if arg.starts_with('/') {
        String::from(arg)
    } else if cwd == "/" {
        alloc::format!("/{}", arg)
    } else {
        alloc::format!("{}/{}", cwd, arg)
    };
    crate::vfs::normalize_path(&raw).unwrap_or_else(|_| String::from("/"))
}

fn execute(line: &[u8], cwd: &mut String) {
    let input = core::str::from_utf8(line).unwrap_or("");
    let mut parts = input.splitn(2, ' ');
    let command = parts.next().unwrap_or("");
    let args = parts.next().unwrap_or("").trim();

    match command {
        "" => {}
        "help" => {
            println!("Rust OS commands:");
            println!("  help          show this help");
            println!("  echo <text>   print <text>");
            println!("  clear         clear the screen");
            println!("  info          memory and uptime information");
            println!("  pci           list discovered PCI devices");
            println!("  netinfo       display network card information");
            println!("  tasks         list scheduled tasks");
            println!("  ls [path]     list directory contents");
            println!("  cat <path>    print file contents");
            println!("  write <p> <t> write text to file");
            println!("  mkdir <path>  create directory");
            println!("  cd <path>     change directory");
            println!("  reboot        restart the machine");
            println!("  shutdown      power off the machine");
        }
        "pci" => {
            crate::pci::scan_bus(|dev| {
                println!(
                    "  {:02x}:{:02x}.{} -> Vendor: {:04x}, Device: {:04x}, Class: {:02x}.{:02x}",
                    dev.bus, dev.device, dev.function, dev.vendor_id, dev.device_id, dev.class_code, dev.subclass
                );
            });
        }
        "netinfo" => {
            if let Some(nic) = crate::e1000::E1000.lock().as_ref() {
                let mac = nic.mac_address();
                println!(
                    "Intel e1000 Gigabit NIC\n  MAC: {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}\n  TX: {} frames, RX: {} frames",
                    mac[0], mac[1], mac[2], mac[3], mac[4], mac[5],
                    nic.tx_count, nic.rx_count
                );
            } else {
                println!("No network device initialized.");
            }
        }
        "echo" => println!("{args}"),
        "clear" => crate::framebuffer::clear(),
        "info" => {
            println!(
                "uptime      : {} timer ticks",
                crate::interrupts::timer_ticks()
            );
            println!("kernel heap : {} KiB", memory::HEAP_SIZE / 1024);
            println!("tasks       : {}", process::snapshot().len());
        }
        "tasks" => {
            for task in process::snapshot() {
                println!("  #{} {:<10} runs={}", task.id, task.name, task.ticks);
            }
        }
        "ls" => {
            let path = if args.is_empty() {
                cwd.clone()
            } else {
                resolve_path(cwd, args)
            };
            match crate::vfs::readdir(&path) {
                Ok(entries) => {
                    for entry in entries {
                        let kind = match entry.node_type {
                            crate::vfs::NodeType::Directory => "dir ",
                            crate::vfs::NodeType::File => "file",
                        };
                        println!("  [{}] {:<16} {} bytes", kind, entry.name, entry.size);
                    }
                }
                Err(e) => println!("ls: error: {:?}", e),
            }
        }
        "cat" => {
            if args.is_empty() {
                println!("usage: cat <path>");
            } else {
                let path = resolve_path(cwd, args);
                match crate::vfs::open(&path, crate::vfs::OpenFlags::READ) {
                    Ok(mut file) => {
                        let mut buf = [0u8; 256];
                        loop {
                            match file.read(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => {
                                    let s = core::str::from_utf8(&buf[..n]).unwrap_or("<binary>");
                                    crate::print!("{s}");
                                }
                                Err(e) => {
                                    println!("\ncat: read error: {:?}", e);
                                    break;
                                }
                            }
                        }
                        println!();
                    }
                    Err(e) => println!("cat: error: {:?}", e),
                }
            }
        }
        "write" => {
            let mut wparts = args.splitn(2, ' ');
            let path = wparts.next().unwrap_or("");
            let text = wparts.next().unwrap_or("");
            if path.is_empty() {
                println!("usage: write <path> <text>");
            } else {
                let path = resolve_path(cwd, path);
                match crate::vfs::open(&path, crate::vfs::OpenFlags::WRITE_CREATE) {
                    Ok(mut file) => match file.write(text.as_bytes()) {
                        Ok(n) => println!("wrote {} bytes to {}", n, path),
                        Err(e) => println!("write: error: {:?}", e),
                    },
                    Err(e) => println!("write: error: {:?}", e),
                }
            }
        }
        "mkdir" => {
            if args.is_empty() {
                println!("usage: mkdir <path>");
            } else {
                let path = resolve_path(cwd, args);
                match crate::vfs::mkdir(&path) {
                    Ok(()) => println!("created directory {}", path),
                    Err(e) => println!("mkdir: error: {:?}", e),
                }
            }
        }
        "cd" => {
            let target = if args.is_empty() {
                String::from("/")
            } else {
                resolve_path(cwd, args)
            };
            match crate::vfs::readdir(&target) {
                Ok(_) => *cwd = target,
                Err(e) => println!("cd: error: {:?}", e),
            }
        }
        "reboot" => {
            println!("Rebooting...");
            crate::power::reboot();
        }
        "shutdown" => {
            println!("Shutting down...");
            crate::power::shutdown();
        }
        other => println!("unknown command: {other} (try 'help')"),
    }
}
