# m1online: online play for Majesty

Online multiplayer for your own copy of Majesty: The Fantasy Kingdom Sim (Majesty HD /
Gold HD on Steam, GOG or any other edition). The game's built-in TCP/IP multiplayer gets
carried over the internet, peer to peer. There's no server to run and no ports to open.
The Majesty 2 version is [m2online](https://github.com/Syenar/m2online).

No game files are changed or included. The installer adds two files to your install:
`version.dll` (the hook) and `m1online.ini` (settings). Uninstall removes them again.

## Playing

1. Download `M1OnlineSetup.exe` from [Releases](../../releases) and run it. It finds your
   Majesty install, or asks you to point at the folder that has `MajestyHD.exe`. If
   DirectPlay (a Windows component the game's multiplayer needs) is off, it offers to
   turn it on.
2. Pick a room code. `PUBLIC` is the open lobby. Any other code (for example `K7QX2M`) is
   private to the friends you share it with.
3. Start the game the usual way, open Multiplayer, choose **Play Online (room PUBLIC)**
   (the mod puts it where the dead GameSpy Arcade option was) and host or join.
   **Play Over LAN (TCP/IP)** also goes online with the mod.

**Server browser:** [syenar.github.io/m1online](https://syenar.github.io/m1online/) lists open
rooms and who's in them, live. Click Join and the game starts in that room. A private room
is listed only if you add `listed=1` to `m1online.ini`.

**Updates:** when the game starts, the mod checks this repository's latest release and,
if there's a newer one, downloads it (checked against GitHub's SHA-256) and uses it from
the next start. `m1online.log` says what happened. Set `update=0` in `m1online.ini` to turn
that off; the setup's "Update" option does the same on demand.

Run the setup again to change your room or name, or to uninstall. Windows SmartScreen
may warn because the exe isn't code-signed: click "More info" > "Run anyway".

If something goes wrong, `m1online.log` in the game folder says what happened. Set
`verbose=1` in `m1online.ini` for a packet-level log.

## How it works

Majesty's multiplayer is Microsoft DirectPlay over TCP/IP. DirectPlay finds games by UDP
broadcast to port 47624 (answered by the DirectPlay helper, `dplaysvr.exe`), then talks to
each player over both TCP and UDP on ports 2300-2400, and puts addresses inside its own
messages. That's why it never worked through home routers.

- **Hook** (`hook/`, Rust, 32-bit DLL). Windows loads it as `version.dll` next to
  `MajestyHD.exe`, and it passes every version.dll call through to the real system DLL.
  When DirectPlay loads its TCP/IP provider (`dpwsockx.dll`), the hook patches that
  provider's Winsock imports:
  - Each player gets a virtual LAN address `10.77.0.N`, and DirectPlay is told that it is
    this machine's address, so the addresses inside its messages make sense to everyone.
  - Broadcasts (looking for games) go to everyone in the room.
- **Menu** (`hook/src/menu.rs`). The GameSpy Arcade entry of the Multiplayer Protocol menu
  opened a dead web link and quit. In memory only, the hook relabels it "Play Online
  (room ROOM)" as the game reads `DataMX\mx_textdata.cam`, and patches two spots in
  `MajestyHD.exe` 1.5.2.24 so that entry behaves like TCP/IP. If the exe is a different
  build (the bytes don't match), the menu is left alone.
  - UDP to `10.77.0.N` goes straight to that player over a hole-punched UDP path.
  - TCP to `10.77.0.N` is carried over that same UDP path (`hook/src/stream.rs`): numbered
    segments, acknowledgements and resending, so both games see an ordinary TCP stream.
  - Everything from the tunnel reaches the game on loopback, and the hook rewrites the
    addresses the game sees (`accept`, `recvfrom`, `getpeername`) to `10.77.0.N`. Game
    queries for the helper get the sender's virtual address filled in, since the helper
    runs outside the game.
- **Finding each other** (`hook/src/signal.rs`, shared with m2online). Public STUN servers
  tell each player its public address. Free public MQTT brokers (HiveMQ, EMQX, Mosquitto,
  all at once) serve as a bulletin board: each player posts an encrypted note with its
  address under a topic derived from the room code. Game traffic never goes through them.
- **Updater** (`hook/src/update.rs`). WinHTTP to the GitHub releases API; a loaded DLL
  can't be overwritten but can be renamed, so the new one is swapped in for the next start.
- **Server browser** (`docs/index.html`, GitHub Pages) reads a shared lobby topic over
  MQTT-over-WebSocket. Its Join buttons are `m1online://join/ROOM` links the installer
  registers.
- **Optional relay** (`relay/relay.ts`, Bun) for players whose routers are both strict
  (symmetric NAT): run it on a reachable machine and set `relay=host:27777`.
- **Installer** (`installer/installer.ts`, Bun, compiled into `M1OnlineSetup.exe`).
- **Tester** (`dptest/`). Two real DirectPlay players (the same system DirectPlay the
  game uses) with the hook loaded. They find each other, join and exchange messages up to
  hundreds of KB. With `M1ONLINE_LAN=0` they can only meet through the tunnel, and
  `M1ONLINE_TEST_LOSS=20` drops 20% of tunnel packets.

## Building

```
cd hook && cargo build --release      # needs: rustup target add i686-pc-windows-msvc
cd hook && cargo test --target x86_64-pc-windows-msvc
cd dptest && cargo build --release --target i686-pc-windows-msvc
cd installer && bun build --compile --target=bun-windows-x64 installer.ts --outfile ../dist/M1OnlineSetup.exe
```

End-to-end test (two players on one PC, tunnel only):

```
set M1ONLINE_ROOM=T123& set M1ONLINE_LAN=0& set M1ONLINE_ANY_EXE=1
start dptest\target\i686-pc-windows-msvc\release\dptest.exe hook\target\i686-pc-windows-msvc\release\m1online.dll host 60
dptest\target\i686-pc-windows-msvc\release\dptest.exe hook\target\i686-pc-windows-msvc\release\m1online.dll join 50 200000
```

Two copies of the real game on one PC: set `<Windowed>1</Windowed>` in
`Documents\My Games\MajestyHD\MajXPrefs`, then start the game twice with
`M1ONLINE_TEST_MULTI=1` (lets a second copy run) and `M1ONLINE_LAN=0`, giving each its
own `M1ONLINE_NAME` and `M1ONLINE_LOG`. Host with Multiplayer, LAN (TCP/IP), Create Game
in one; the other lists the game, joins, chats and starts a match.

## Releasing

Attach `m1online.dll` (the hook as built, `hook/target/i686-pc-windows-msvc/release/m1online.dll`)
to every release next to `M1OnlineSetup.exe`, and bump the version in `hook/Cargo.toml` and
`installer/installer.ts`. The in-game updater and the setup's Update option download that DLL
from the newest release, pre-releases included.
