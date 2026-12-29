# Yanyana

**Use two Windows PCs like one desktop.** One keyboard and mouse, a shared clipboard, file transfer, and live windows you can slide to the other screen.

[Türkçe](README.tr.md)

![Yanyana](docs/home.png)

*Yan yana* is Turkish for "side by side".

> **Early version.** So far it has only been tested on two Windows 11 PCs. Expect rough edges, and please report what breaks.

## What it does

- **One keyboard and mouse.** Move the pointer past the edge of the screen and you are on the other PC. Either PC's keyboard and mouse work.
- **Live windows.** Grab a window by its title bar, push it to the other screen, and keep using it there, with sound. The program keeps running on its own PC; only its picture travels. Up to 6 windows at once in each direction, and you can resize them.
- **Shared clipboard.** Copy text or files on one PC and paste them on the other.
- **Files.** Browse the other PC's folders and drag files in or out.
- **English and Turkish**, following the Windows language.

## Getting started

Both PCs must be on the same local network.

1. Put `yanyana.exe` in its own folder on both PCs, somewhere you can write to. Settings are stored next to it.
2. Open it on the first PC, choose which side the other PC is on, and press **Show a code**.
3. Open it on the second PC, choose the side there too, press **Enter a code**, and type the name and the code from the first PC.
4. Press **Done** on the first PC. If Windows asks about the firewall, allow private networks.

Yanyana then lives next to the clock. Click its icon to open it. To pair again, quit it, delete `yanyana.ini` on both PCs, and start over.

If the PC name is not found, type the first PC's IP address instead.

The program is not signed, so Windows SmartScreen may warn you the first time.

## Shortcuts

| Keys | What it does |
| --- | --- |
| `Ctrl+Alt+Home` | Bring the mouse back to its own PC |
| `Ctrl+Alt+←` / `Ctrl+Alt+→` | The arrow pointing at the other PC sends the active window there; the opposite arrow brings the last one back |

## Security

- The connection is encrypted with the [Noise protocol](https://noiseprotocol.org/) (`NNpsk0`, ChaCha20-Poly1305). The key comes from the pairing code, which is random and never sent over the network.
- **Pair only PCs you own or trust.** A paired PC can type and click on the other one, and can read and write files in Desktop, Downloads, Documents and drive D.
- `yanyana.ini` holds the key. Do not share it.
- It uses port 24817 (TCP and UDP) and is meant for a local network. Do not open that port to the internet.
- The code has not had an independent security review.

## Known limits

- It connects exactly two PCs.
- Windows that run as administrator, and the lock screen, cannot be controlled unless Yanyana also runs as administrator.
- Live windows need a graphics card with an H.264 encoder.
- Files copied on the other PC paste into File Explorer and the desktop. Some programs, such as chat apps and browsers, may not accept them; paste to the desktop first.
- Windows 10 has not been tested.

## Building

Install [Rust](https://rustup.rs/) with the MSVC toolchain, then:

```
cargo build --release
```

The program is `target\release\yanyana.exe`. Run the tests with `cargo test`.

The comments in the code are in Turkish.

## Settings

`yanyana.ini` also accepts:

| Setting | Meaning |
| --- | --- |
| `side=left` or `side=right` | Where the other PC is |
| `peer=NAME` | The PC to connect to. Leave it out on the PC that waits |
| `port=24817` | Use the same port on both PCs |
| `lang=en` or `lang=tr` | Interface language |

## Author

Made by **Cebrail Uğur**, [cebrail.buzza.com.tr](https://cebrail.buzza.com.tr), with the help of Claude.

Released under the [MIT License](LICENSE).
