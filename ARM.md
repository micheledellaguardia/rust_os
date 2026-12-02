# ARM porting plan for `rust_os`

Date: 2026-11-30

## Goal and confirmed decisions

Make the existing mini Rust OS boot and be usable on a Raspberry Pi, while keeping
the current x86_64/QEMU build working.

Decisions taken with the user:

- **Target:** Raspberry Pi 3 / Pi Zero 2 W (BCM2837-class, Cortex-A53, AArch64).
  One port covers both boards; the DTB and firmware files select the board.
  Raspberry Pi Pico / RP2040 and 32-bit Pi 1 / Pi Zero are explicitly out of scope.
- **Scope:** serial shell first (first compatibility milestone), then full
  feature parity in later phases (framebuffer + networking).
- **Networking on ARM:** SLIP over the PL011 UART, with a shell/SLIP mode switch
  so both can share the single header UART. No USB host stack.
- **Development order:** QEMU `-M virt` first, QEMU `-M raspi3b` second,
  real hardware last.

## Current state (what makes this a port, not a config change)

The kernel is bare-metal x86_64 and BIOS-booted:

- Root `Cargo.toml` is a build harness: `bootloader = "=0.11.17"` with `bios`
  feature plus a `kernel` artifact dependency targeting `x86_64-unknown-none`.
  `build.rs` produces `bios.img`; `rust-toolchain.toml` installs only the x86_64
  target (nightly `nightly-2026-10-13`; note `README.md` incorrectly says
  `nightly-2025-02-01`).
- `kernel/src/main.rs` uses `bootloader_api::entry_point!` and a `BootInfo` with
  a fixed physical-memory offset.
- x86-specific modules: `gdt.rs`, `interrupts.rs` (IDT, 8259 PIC, PIT),
  `keyboard.rs` (PS/2 ports), `serial.rs` (16550 I/O ports), `memory/mod.rs`
  (`OffsetPageTable`, CR3), `process/mod.rs` (naked `iretq` ISR, `hlt`),
  `pci.rs`, `e1000.rs`, `net.rs` (hardcoded QEMU `10.0.2.15`).
- `framebuffer.rs` depends on `bootloader_api::FrameBuffer`.
- Arch-neutral and reusable unchanged: `linked_list_allocator`, `smoltcp`,
  `font8x8`, `spin`, shell command logic, HTTP response handler.

## Architecture strategy

1. Keep the x86_64 harness and scripts untouched. Add a separate ARM build
   harness crate because Cargo artifact dependencies pin a fixed target and the
   current root harness cannot simply be retargeted.
2. Split the kernel into a generic core (allocator, scheduler logic, shell,
   smoltcp, console renderer, HTTP handler) plus `arch/x86_64` and
   `arch/aarch64` platform modules. Small duplication between crates is
   acceptable at first; converge later.
3. Use `#[cfg(target_arch = ...)]` in shared modules where a split into separate
   crates would create too much churn.
4. Validate every phase in QEMU before touching an SD card.

## Phase 0 — groundwork

- Add `aarch64-unknown-none` to `rust-toolchain.toml`; install
  `qemu-system-aarch64` and `llvm-objcopy`/cross `objcopy`.
- Create `arm/` harness crate with its own `Cargo.toml` and `build.rs`.
- Add `build-arm.sh` and `run-arm.sh`; leave `build.sh`, `run.sh`,
  `run-image.sh`, `make-usb-image.sh` intact.
- Fix the toolchain nightly mismatch in `README.md` when docs are updated.

## Phase 1 — boot, memory, serial

- AArch64 entry at `0x80000` with the standard ARM64 image header (branch
  opcode plus DTB offset), raw binary via `objcopy -O binary`; clear BSS, set up
  stack, handle EL2 (stock armstub) or EL1 entry and drop to EL1.
- Minimal no_std DTB parser (in-house or `fdt` crate) for `/memory`,
  `/reserved-memory`, `/chosen`, `/soc/serial@3f201000`, timer and
  interrupt-controller nodes. DTB pointer arrives in `x0`.
- Build initial AArch64 page tables: `TTBR0_EL1`, `MAIR_EL1`, `TCR_EL1`,
  `SCTLR_EL1`; map kernel/heap as normal memory and MMIO as `nGnRnE` device
  memory. Exclude kernel image, DTB and framebuffer from usable RAM.
- DTB-backed frame allocator feeding the existing `linked_list_allocator`; new
  `wfi`-based panic handler.
- PL011 UART MMIO driver at `0x3F201000` replacing port-I/O `serial.rs`;
  `config.txt` needs `enable_uart=1` to route GPIO14/15 and stabilise the clock.

**Milestone:** `Rust OS v0.1.3` banner appears over PL011 serial in QEMU `virt`,
then in `raspi3b`.

## Phase 2 — timer and preemptive scheduler

- Start with the legacy BCM system timer + GPU interrupt controller (works with
  the stock armstub); optionally migrate later to GIC-400 with a custom
  GIC-enabled armstub and the ARM generic timer PPI.
- Set up `VBAR_EL1` vectors and IRQ EOI handling; replace the x86 55 ms PIT
  approximation with a real millisecond clock so `smoltcp::time::Instant`
  timeouts behave correctly.
- Rewrite `process::timer_isr` / `restore_asm` for AArch64: save `x0`–`x30`,
  `ELR_EL1`, `SPSR_EL1`, switch SP, restore and `eret`. Initial task frames need
  valid `SPSR_EL1` (DAIF masked) and 16-byte stack alignment. Replace `hlt`
  with `wfi` in idle/worker tasks.

**Milestone:** `tasks` shows round-robin switching and `info` uptime advances.

## Phase 3 — interactive serial shell (first compatibility release)

- UART RX ring buffer feeding the existing `read_char()` interface; remove
  `pc-keyboard` and PS/2 from ARM builds.
- `shell.rs` runs unchanged: `help`, `echo`, `clear`, `info`, `tasks`.
  `pci` / `netinfo` report "unavailable on ARM" until Phase 4.
- SD-card image builder assembling a FAT32 boot partition with `bootcode.bin`,
  `start.elf`, `fixup.dat`, board DTB (`bcm2837-rpi-3-b.dtb` for Pi 3,
  `bcm2710-rpi-zero-2-w.dtb` for Zero 2 W) and `config.txt` containing
  `arm_64bit=1`, `kernel=kernel8.img`, `enable_uart=1`, `dtb=...`.
  Never call `dd` automatically: print the command, as `make-usb-image.sh`
  does today.

**Milestone:** shell usable over a USB-TTL adapter on real Pi 3 / Zero 2 W.
This is the definition of "compatible" for the first ARM release.

## Phase 4 — full parity

### Framebuffer

- Program the VideoCore mailbox property channel at `0x3F00B880`: allocate a
  framebuffer (e.g. 1024x768x24), enable it, read back pitch/width/height and
  bus address; convert the bus address to an ARM physical address and map it.
- Feed a generic framebuffer descriptor into the existing `framebuffer.rs` 8x8
  glyph renderer and scroll logic (remove the direct `bootloader_api::FrameBuffer`
  dependency from the core).

### SLIP networking

- Add a small UART demultiplexer above PL011 so shell and SLIP share the single
  header UART: default shell mode; host sends an escape sequence such as
  `~~~slip` to enter framed SLIP mode and `~~~exit` to return.
- Implement `smoltcp::phy::Device` over SLIP frames: END `0xC0`, ESC `0xDB`,
  escaped `0xDC` / `0xDD`, MTU 1500, RX/TX buffers. Keep the e1000 adapter as
  the x86 implementation behind a generic `Nic` trait so the TCP/HTTP code in
  `net.rs` is shared.
- Static point-to-point configuration: kernel `10.0.0.2/32`, peer `10.0.0.1`;
  host helper script (`tools/slip-host.sh`) using `slattach`/`socat` to bring
  up `sl0`, then `curl http://10.0.0.2/`.
- Update `netinfo` to show SLIP statistics and update README access
  instructions (the ARM port does not use QEMU's hostfwd 8080 -> 80 mapping).

**Milestone:** HTTP server reachable over the serial link on real hardware.

## Phase 5 — tooling and documentation

- `build-arm.sh` produces `kernel8.img`; `run-arm.sh` defaults to `-M virt` with
  `-M raspi3b` as an option, forwarding `-serial stdio` and a serial socket.
- README: x86/ARM feature matrix, exact Pi 3 vs Zero 2 W firmware and DTB
  differences, build/flash/test instructions, known limitations (no PS/2, no
  PCI, SLIP bandwidth).

## File-level impact

- New: `arm/` harness (`Cargo.toml`, `build.rs`),
  `kernel/src/arch/aarch64/{boot,dtb,mmu,exceptions,timer,serial,mailbox}.rs`,
  `tools/slip-host.sh`, `build-arm.sh`, `run-arm.sh`, SD-image builder.
- Adapted with `#[cfg(target_arch)]`: `kernel/src/main.rs`,
  `memory/mod.rs`, `process/mod.rs`, `interrupts.rs`, `framebuffer.rs`,
  `serial.rs`, `shell.rs`, `net.rs`.
- Deferred to Phase 4 on ARM: `pci.rs`, `e1000.rs` (x86-only implementations
  behind `Nic`).
- Unchanged: existing x86 scripts and image flow.

## Risks and mitigations

- GIC-400 on BCM2837 is disabled by the stock armstub: start with the legacy
  timer/IRQ path; only add a custom armstub if higher fidelity is needed.
- Pi 3 / Zero 2 W have no directly attached Ethernet MAC: SLIP over UART avoids
  writing a DWC2 USB host stack.
- Only one header UART is available: the shell/SLIP mode switch avoids pin-mux
  conflicts between PL011 and mini UART.
- Framebuffer address translation from VideoCore bus addresses to ARM physical
  addresses must be validated on real hardware, not just QEMU.
- Keep each phase independently testable in QEMU so hardware debugging is
  limited to driver-specific issues.
