# HiganRTool technical notes

[日本語](./TECHNICAL.md) ・ [README](./README.en.md)

This document explains how HiganRTool works, for people involved in developing the tool, engineers, and anyone concerned about security.
For how to play, see the [README](./README.en.md).
Values (limits, timeouts and so on) are taken from constants in the source in this repository.
If this document and the source disagree, treat the source as correct.
This document was written by AI (see "[About the use of AI](./README.en.md#about-the-use-of-ai)" in the README).

## Contents

1. [Overview](#1-overview)
2. [Hooking into the game](#2-hooking-into-the-game)
3. [Synchronization](#3-synchronization)
4. [Networking](#4-networking)
5. [Connecting](#5-connecting)
6. [Room server](#6-room-server)
7. [Spectating](#7-spectating)
8. [Replays](#8-replays)
9. [Automatic updates](#9-automatic-updates)
10. [Logs and personal data](#10-logs-and-personal-data)
11. [Security](#11-security)
12. [Building and testing](#12-building-and-testing)
13. [Prior work](#13-prior-work)


## 1. Overview

The tool is a Rust workspace (`Cargo.toml`) plus a server written in TypeScript.
The game is 32-bit, so every Rust part is built for `i686-pc-windows-msvc` (static CRT).

- **Loader** (`src/loader`, `HiganRTool.exe`): Starts the game suspended, makes it load the DLL, and then lets it run. Before that, it checks for updates.
- **DLL** (`src/dll`, `HiganRTool.dll`): The main part, running inside the game process. It handles hooks, reading and writing game memory, drawing, sending and receiving UDP, and talking to the room server.
- **Core** (`src/core`): The part that does not depend on Win32. It holds protocol encoding and decoding, the connection state machine, the delay and rollback state machines, connection codes, replay parsing, and so on. `#![forbid(unsafe_code)]` forbids `unsafe`, and every byte that arrives from the network is parsed here.
- **Room server** (`src/server`): A small server on Cloudflare Workers and Durable Objects. It only relays connection codes, runs the random-match queue and the spectator list, issues seat tickets for spectating rooms, and redirects update downloads.
- **Simulated opponent (peer simulator)** (`src/peer_sim`, `peer_sim.exe`): A test opponent that speaks the protocol without the game. It is not shipped.
- **Manifest signing tool** (`src/manifest_sign`): Used by the distributor to sign the manifest, the hash list of the update files served at `/update/manifest`. It is not shipped.
- **Replay Repair Tool** (`HiganRTool_replay_fix.exe`): Fixes the header of replays saved by v1.0.0 when the two players used different charge settings. It never changes the original files.

`unsafe` is confined to the layers of the DLL and loader that touch Win32, hooks and game memory, and each use has a `// SAFETY:` comment explaining why it is sound.

```mermaid
flowchart LR
  subgraph PC_A["Player A's PC"]
    LA["HiganRTool.exe"] -->|"start and load DLL"| GA["th09.exe + HiganRTool.dll"]
  end
  subgraph PC_B["Player B's PC"]
    LB["HiganRTool.exe"] -->|"start and load DLL"| GB["th09.exe + HiganRTool.dll"]
  end
  RS["Room server (Cloudflare Workers + Durable Objects)"]
  ST["Public STUN servers (2)"]
  W["Spectators (up to 10)"]
  GA <-->|"WebSocket (matchmaking only)"| RS
  GB <-->|"WebSocket (matchmaking only)"| RS
  GA -->|"STUN"| ST
  GB -->|"STUN"| ST
  GA <-->|"UDP (encrypted)"| GB
  GA -->|"UDP (encrypted)"| W
```

Match traffic goes directly between the two players' PCs over UDP.
The room server is used only until the players find each other; match traffic never passes through it (during the match, only a connection that keeps the room in use stays open).


## 2. Hooking into the game

### 2-1. Launch and injection

The loader works in this order (`src/loader/src/launch.rs`):

1. Check that the DLL exists.
2. Read the `th09.exe` file and check that it is ver.1.50a (2-2).
3. Call `CreateProcessW` with `CREATE_SUSPENDED`, creating the game process with its main thread suspended.
4. Write the DLL's absolute path into the game process with `VirtualAllocEx` and `WriteProcessMemory`.
5. Make the game call `LoadLibraryW` through `CreateRemoteThread`, and wait for it to finish (up to 60 seconds; after 10 seconds it tells you that security software may be checking it).
6. Free the memory and let the game run with `ResumeThread`.

If any step fails, the loader ends the game, which has not run a single instruction yet, with `TerminateProcess`.
If it let the game run, a game without the DLL would start and could be mistaken for one started through HiganRTool.

The game takes no arguments, so `lpCommandLine` of `CreateProcessW` is NULL (`src/loader/src/real.rs`).
In that case Windows uses the executable's path, without quotes, as the command line.
Discord's game capture recognizes the game by its command-line string.
Because the form is the same, an entry registered when the game was started from another tool works as it is.
The game does not use the contents of the command line.

Before starting the game, the loader checks that the game is not already running (`src/loader/src/single.rs`, `src/core/src/game_running.rs`).
If it is running, the loader starts nothing and exits after showing "Touhou 9 is already running."
A game started second detects the double launch and exits, but it writes out `th09.cfg` as it does so. This check prevents that.

- **Mutex that prevents a double launch**: When the game starts, it creates a named mutex, `Touhou 08 App`.
  A plain launch, other launchers and HiganRTool all lead to this mutex being created.
  The loader does not start the game if a mutex with this name already exists.
  In a normal launch, the loader does not change this name, because thprac finds the running game by it.
  Only development launches make this mutex nameless, so that they do not collide with a game the user is playing. They also skip the check of the name.
- **`th09.exe` with the same path**: The loader also looks in the process list for a `th09.exe` with the same path.
  A game started by a development launch has a nameless mutex, so the check above does not find it.
  Differences in case, `..` and the `\\?\` prefix are normalized before the paths are compared.
- **Simultaneous launches**: When two loaders run at almost the same time, there is a moment when neither `th09.exe` is in the list yet.
  So a mutex serializes the span from the check to the end of the launch, and only one loader can proceed.
  The name of this mutex is derived from the game path with FNV-1a (64-bit).
  If another loader holds it, the loader does not start the game.
- **When the check is impossible**: If neither the process list nor the mutex can be obtained, the loader starts the game anyway.
  Not being able to start the game at all is worse than a double launch.

In some old Wine versions (such as CrossOver on Mac), `bcryptprimitives.dll` lacks `ProcessPrng` or has it only as a stub (an empty function that aborts when called) (`src/prng_shim`).
Rust's standard library gets the random seed for `HashMap` from this function, so without a workaround the loader and the DLL would crash around startup.
So the `build.rs` of the loader and the DLL specifies `/DELAYLOAD:`, which delays loading this DLL until the first call. MSVC's delay-load hooks then substitute a replacement function.

- When the DLL cannot be loaded, or has no `ProcessPrng` export: the failure hook substitutes it.
- When the export exists but is a stub: the notification hook substitutes it. This hook substitutes only on Wine.

On Windows, the real `ProcessPrng` is used.
The replacement gets random numbers from `SystemFunction036` (RtlGenRandom) in `advapi32.dll`. Only if that is unavailable does it fall back to non-cryptographic random numbers.
This seed is used only for `HashMap`. Cryptographic keys never go through this path (the DLL gets them directly from `BCryptGenRandom`).
When the loader uses the replacement, it writes the number of uses to the loader's log.

The DLL's `DllMain` runs under the loader lock, so it does no heavy work.
It does only the following and returns.

1. It refuses a second load of the DLL with a per-process named mutex.
2. It patches the sites that must be patched before the game's main thread runs:
   - The call that creates the window
   - The startup measurement, vsync, the wait while the device is lost, and the fps measurement
   - The gamepad D-pad entry
   - The two calls that save a replay, and the call that draws the items of the end-of-match menu
   - The fix for the bug where the game closes when you reach stage 9 of Story or Extra with Lyrica in her 2P color (`[bugs] lyrica_2p_color`; `src/dll/src/lyrica_color_win.rs`)
3. It starts one thread that handles logging and installs hooks. It also starts one thread for the gamepad D-pad queries and one for the replay mark.

The first of the threads in step 3 verifies and installs all other hooks.

### 2-2. Version check

Both the loader and the DLL check that the `th09.exe` file is ver.1.50a, by comparing values in the PE header and the bytes at the entry point (`src/core/src/pe.rs`).
If any of them differs, the loader does not start the game and the DLL writes nothing to memory.
Other versions of the game are not supported.

### 2-3. Hook sites

Hook sites (the places in the game's code that the tool rewrites) are kept in one table with the location, the expected bytes and the instruction boundaries (`src/dll/src/th09_addr.rs`).
Before writing, the tool compares the current bytes at that location with the expected bytes, and writes nothing to a site that does not match.
If another tool has already patched a site, this keeps HiganRTool from breaking that patch.

There are mainly two kinds of patch:

- **Call target replacement**: Rewrites only the 4-byte target of an instruction that calls a game function, so that it calls a function of the tool instead. No trampoline is needed.
- **Inline detour**: Rewrites the first 5 bytes at an instruction with a `jmp` to a function of the tool. The original instructions are moved to a trampoline. So that moving them does not change what they do, this is used only on runs of instructions that are 5 bytes or longer and contain no relative jumps or calls.

The tool writes a patch in the following steps.
It suspends the other threads first, so that it never rewrites an instruction another thread is in the middle of executing.

1. Suspend every thread except its own.
2. Check that no thread's EIP is inside the range to be rewritten. If one is, resume all threads, wait briefly and start again from step 1 (up to 50 times).
3. With the threads still suspended, read the bytes at the site again and verify that they match the expected bytes.
4. Write the patch.
5. Restore the page protection and flush the instruction cache.

The main sites are:

| Location | How it is patched | How it is used |
|---|---|---|
| The call to the routine that reads input every frame | Call target replacement | Input replacement and waiting for the opponent (2-4, 3-2) |
| The exit that skips the game update and only draws | Verified only (not rewritten) | Return point when the opponent's input does not arrive in time (3-2) |
| The call to the routine that waits for the time at the start of a frame | Call target replacement | Frame pacing (3-7) |
| The call to the routine that updates the game state within a frame | Call target replacement | Runs the update several times for rollback re-simulation and spectator fast-forward (3-3, 7-6) |
| Just before the end of drawing (`EndScene`) | Inline detour | Draws the tool's text and menus |
| The call to the routine that starts a match | Call target replacement | Detects the start of a match |
| Just after a replay is saved and its file is closed | Inline detour | Detects that a replay was saved (8) |
| The call that creates the window (`CreateWindowExA`) | Call replacement (inside `DllMain`) | Applies the size and position from `[window]` |
| The two calls to the replay-saving routine (the save screen, and the game's built-in netplay auto-save) | Call target replacement (inside `DllMain`) | Keeps the buffer size estimate from coming out too small before saving, and adds the mark after saving (8-2) |

### 2-4. Input replacement

The game keeps input in three parts: 1P, 2P, and the two combined.
HiganRTool produces these three parts with the same building blocks as the game's own built-in netplay.

1. **Read the local input**: The tool has the game's own input-reading function read the local input as 1P. The value follows the 1P key configuration.
   When the 1P input device is a gamepad, the tool also adds the input that the game itself reads for both players combined. This makes the keyboard (FULL layout) work too.
   As a result, if a different gamepad is selected as the 2P input device and it is connected, that gamepad's input is mixed in as well.
   Until the match is set, input is read the game's own way.
2. **Limit the values sent**: Only the bits for Z, X, Shift, Esc, Ctrl and the directions are sent to the opponent (`MATCH_SEND_MASK` = `0x01FF`; `src/core/src/input_model.rs`).
   Ctrl is used for skipping dialogue and for random character / map select.
   Bits received from the opponent also take effect in your own game, so keys such as the screenshot key are not sent.
   The values received from the opponent are masked the same way before they are given to the game. Even if an opponent using a modified tool sets other bits, they do not trigger screenshots or the like on your PC.
3. **Give the input to the game**: The tool puts the two values in 1P/2P order and lets the game's own input-building function produce all three parts. The game itself also produces the previous frame's value, the press and release edges, and the key-repeat count, so the rules are the same as in the unmodified game.

The local input is read at the same point as in the unmodified game (the start of the input update), so reading input adds no delay.

The tool also makes the D-pad (POV) work on gamepads whose D-pad the game does not read (`[pad] pov`; `src/dll/src/pad_extra.rs`, `src/dll/src/pad_extra_win.rs`).
It replaces the calls to the game's gamepad-reading function and adds the D-pad direction bits to what the original function returns.
A separate thread asks Windows about once a second whether each gamepad has a D-pad (`joyGetDevCapsW`).
While that query runs, the game thread's own gamepad read has to wait, so the tool does not ask during a match and uses the previous answer.
As a result, the D-pad of a gamepad first connected in the middle of a match works only after returning to the character selection screen or the menu.

### 2-5. Where the tool writes

The tool does not modify files in the game folder (exe, settings, save data, `replay\`).
The only place it newly writes inside the game folder is `Replay_HiganRTool\` (8).
The one exception is a replay that the user saved from the game's menu.
Once the game has finished saving it, the tool appends one USER chunk (a block of extra information that can be attached to a replay) to the end of that single file (8-2).
No other byte is changed.
Settings (`HiganRTool.ini`), logs and similar files go in the tool's own folder.

### 2-6. Rules for code on the game thread

Keeping latency as low as possible comes first, so code that runs on the game thread follows these rules:

- It does not allocate on the heap (only fixed-size arrays and ring buffers; `src/core/tests/alloc_check.rs` checks this).
- It does no blocking work such as file I/O. Log lines are pushed to a ring buffer and written by another thread.
- It does not panic. Each hook entry is wrapped in `catch_unwind`; if it ever panics, that entry passes straight through to the original code from then on, and the game keeps running as if unmodified.


## 3. Synchronization

The tool relies on the game being deterministic: if both players run the game with the same sequence of inputs, they get the same result.
It never sends the screen or game state; it exchanges inputs only.

### 3-1. Frame numbers

- **capture_frame**: The frame at which the local input was read.
- **delay**: The input delay in frames.
- **apply_frame** = capture_frame + delay: The frame at which both players use that input.

Right after the start, apply_frames 0 to delay−1 run with input 0 on both sides.
A **seg** (segment) is a number that goes up by one each time the game enters the match scene (including rematches).
Frame numbers restart from 0 in each seg.

### 3-2. Delay netcode

This method waits until the opponent's input arrives.

- **Sending**: The local input is sent over UDP as soon as it is read.
- **Waiting**: If the opponent's input is missing, the tool waits up to 16 ms. Each time a receive event arrives, it checks whether the opponent's input has come. While waiting, it also resends, every 4 ms, its own inputs that the opponent has not yet acknowledged.
- **When it does not arrive**: If nothing arrives within 16 ms, that frame only draws and does not advance the game update (the hook returns to the exit that skips the game update). This is the same exit the game's built-in netplay uses when it waits. Drawing and window message handling keep running, so the waiting indicator and cancel still work.
- **Wait at the start of the frame** (`[netplay] head_wait`): The tool also waits up to 16 ms for the opponent's input before it reads the local input. When the two PCs' frames are out of phase, the side that runs ahead has to wait for the opponent's input. Waiting after the local input is read would add that time to the input latency. So the wait is moved to before the input is read.

### 3-3. Rollback netcode

This method runs frames whose opponent input has not arrived on a prediction, then rolls back and re-simulates them when the real input arrives.
Rollback is used when either player chooses it; the delay netcode is used only when both choose delay.

The following symbols are used in the explanation.

- **D**: The delay (input delay) under rollback. It is set the same way as for the delay netcode (3-4). apply_frame = capture_frame + D, as in the delay netcode.
- **N**: The frame about to be updated.
- **F** (confirmed frontier): The frame after the last frame for which both players' real inputs are known.
- **R**: The prediction limit (default 8, range 1–16). It is a local setting and is not sent over the network.

The game advances as follows.

- **Prediction**: If the opponent's input has not arrived, the tool repeats the opponent's last confirmed input and goes on.
- **Prediction limit**: When N − F reaches R, the game waits as in the delay netcode.
- **Redoing frames**: After `Present`, if the opponent's input has arrived, the tool re-simulates in this order:
  1. Restore the snapshot (the state at the start of F).
  2. Update with confirmed input up to the new F.
  3. Take a new snapshot.
  4. Update with predicted input up to N.

Only one snapshot of the game state is kept.
Because re-simulation happens after `Present`, it adds no time between reading input and `Present`.

The following mechanisms are also used.

- **What is snapshotted**: The game's global variable ranges and the regions for players, bullets, enemies, effects and so on.
- **Rolling back allocations**: During a match, memory that the game thread allocates comes from a single region reserved by the DLL (the arena; 16 MiB by default) (`src/core/src/arena.rs`). The snapshot includes the allocator state, so restoring it also rolls back allocations and frees. The same sequence of allocations returns the same addresses.
- **Scene boundaries**: If a scene change or similar happens while running on prediction, the game waits until F catches up. Prediction never crosses a scene boundary.
- **Time sync (evening out progress)**: Each side estimates how many frames it is ahead of the opponent, from the ACK in the opponent's INPUT and the last frame of the inputs that INPUT carries. Only the side that is ahead inserts render-only frames, at most one every 3 frames, to even things out.
- **Sound effects**: A sound effect that first occurs during re-simulation is played once, after the re-simulation. By default, hit sounds and cut-in sounds are held until they are confirmed (`rollback_hit_se`, `rollback_cutin_se`).

### 3-4. Delay and auto

The delay can be set to `auto` or to 0 to 8 frames.
For both netcodes, the initial value comes from the "Delay" item in the menu or from `[netplay] delay` in `HiganRTool.ini` (`auto` or `0` to `8`; the default is `auto`).
Both players can change it with Ctrl+number key, even during a match (9 is auto).
A change by the guest is a request to the host.
The host (one of the two players, decided when connecting; 4-2) puts a schedule, "from this frame, the delay is x", into INPUT, and both players switch at that same frame.
Because the switch is tied to a frame number rather than to the moment of the key press, network latency cannot make the two input sequences diverge.

Auto picks a recommended value from the round-trip time (RTT):

- **Recommended value**: Based on the one-way time (RTT ÷ 2) divided by one frame (1000 ÷ 60 ms), clamped to 1–8. It is 0 only when the round trip is small and stable.
  - Delay netcode: the one-way frames rounded up (⌈RTT × 3 ÷ 100⌉). Anything lower makes every frame wait for the opponent's input.
  - Rollback: half of the one-way frames, rounded to the nearest (an exact half goes down). Prediction covers the other half. 30 ms RTT gives 1, 150 ms gives 2, 280 ms gives 4, 400 ms gives 6.
  - When it is 0: the largest of the last 8 round trips is at most 8 ms with the delay netcode or 16 ms with rollback. A single round trip above that rules it out. It is also not 0 until the round trip has been measured 3 times.
- **RTT**: The median of the last 8 PING/PONG exchanges, sent once per second. PONG is answered by the receive thread, so the length of a game frame is not included.
- **Re-evaluation**: The value is re-evaluated only at the following times. It does not follow the RTT during a match.
  - When the host presses Ctrl+9
  - When the guest asks for auto
  - At the start of each seg

  If the RTT wavers around a boundary, the value would change every match. To prevent that, the value goes up only if "RTT − 5 ms" still gives a higher recommendation, and goes down only after two lower recommendations in a row.

### 3-5. Synchronizing the selection screens

In menus such as character select, the two players exchange their menu inputs and both operate the same screens.
Only the key presses that move to another screen (confirm and cancel) are put in order by the host, and both players apply them in that order (STEP_REQ and STEP).
A screen change cannot be undone afterwards, so the screens would diverge if the two players moved on with different key presses.
The final choices (character, color, map, random seed and so on) are exchanged in SELECT and verified.
When both players select "妖怪 対 妖怪" in Match Mode, the match is set (READY).

### 3-6. Sync check (CHECK)

At frame 0 of each seg and every 30 frames after that, both players send and compare these values (`src/core/src/check.rs`):

- The RNG state and the number of RNG draws
- Both players' lives

Under rollback, only confirmed frames are compared.
If any value differs, the tool sends BYE (reason: desync) to the opponent, ends the connection and stops the match.
If it went on after a mismatch, the two players' screens would show two different matches.
On screen, the tool asks the players to send the logs to GitHub Issues.

### 3-7. Frame pacing

HiganRTool does the frame pacing (timing the start of each frame) itself.
It replaces the call to the routine that waits for the time at the start of a frame, and waits there in place of the game's own clock.
It reads the display mode every frame and chooses how to wait.

- **Windowed**: Frames are spaced at 60.000 fps in integer `QueryPerformanceCounter` units.
  Each deadline (the time the next frame starts) is computed as "base time + ⌊j × QPF ÷ 60⌋", so rounding errors do not accumulate (j is the number of the interval counted from the base time).
  A frame starts at the moment of its deadline, and there is no wait before `Present`.
  A late frame is not made up for; the phase of the grid is kept.
  `[pacing] wait` selects how to wait for the deadline.
  - `passive` (default): Sleeps on a high-resolution waitable timer until a margin before the deadline. It then yields with `Sleep(0)`, and spins for the last 1 ms.
  - `active`: Keeps yielding with `Sleep(0)` until the deadline. Latency is slightly lower and the processing load is higher.

  The chosen way of waiting never changes, even when frames keep starting late.
  How long to sleep and how large the margin is are decided in `src/core/src/pacing_hybrid.rs`.
- **Fullscreen**: If the device's `PresentationInterval` is `IMMEDIATE` (no vsync), frames are spaced the same way as in windowed mode. Otherwise the tool leaves pacing to the game's own clock and vsync.
- **Vsync** (`[pacing] vsync`): The game asks for the custom.exe "no vsync" flag at two places (startup and the end of its refresh-rate measurement).
  The tool replaces those two calls and answers with the `HiganRTool.ini` value.
  - `off` (default): Answers "no vsync". The game skips the refresh-rate measurement at startup and creates the fullscreen device with `IMMEDIATE`. So, as in "Fullscreen" above, it runs on the same 60.000 fps grid as windowed mode.
  - `on`: Answers "use vsync".
  - `game`: Answers with the saved value.

  The saved value in `th09.cfg` is not changed.
- **Lost device**: While a fullscreen device is lost (another window is in front), the game's main loop keeps calling `TestCooperativeLevel` without sleeping.
  To keep the processing load from staying high, the tool replaces that call and sleeps 10 ms each time it fails.

Do not use it together with another tool that does frame pacing (both patch the same site).

### 3-8. Latency policy

Minimizing input latency takes priority over everything else.

- Input is read just before the game reads it, and sent immediately.
- While waiting for the opponent, the tool checks each time a receive event arrives, not at a fixed interval.
- Every packet carries all recent unacknowledged input, so a single lost packet is filled in without waiting for a resend.
- There is no DTLS, SCTP or WebRTC in between; encryption (see 4-3) runs directly on plain UDP (its cost is on the order of microseconds per packet).
- Work for the room server, spectators and replays is done off the game thread.


## 4. Networking

### 4-1. Packet layout

A UDP datagram is at most 1200 bytes (to stay under the path MTU).
Byte order is little-endian.
Every packet starts with a 12-byte header:

| Offset | Size | Content |
|---:|---:|---|
| 0 | 4 | magic `"HGRT"` |
| 4 | 1 | Protocol version (currently 10) |
| 5 | 1 | Type |
| 6 | 2 | Reserved (0) |
| 8 | 4 | session_id (random number chosen by the side that starts the connection) |

UDP guarantees neither order nor delivery, so the tool handles ACKs and resending itself for each message type.
Each type has a fixed body length, and packets of the wrong length are dropped.

### 4-2. Types

The "Direction" column uses the following roles.

- **Coordinator**: The side that runs the connection handshake and sends AGREE. It is the side whose HELLO carries the larger role_nonce (a random number).
- **Host / guest**: The roles during a match. The host decides the order of screen changes and the delay schedule, creates the spectator records and sends them to spectators. The coordinator does not necessarily become the host (how the host is decided is explained after the table).
- **Relay / child**: Roles among spectators. A relay sends the spectator records it received from the host to other spectators. A child is a spectator that receives them from a relay (7-1).

| Value | Name | Direction | Content |
|---:|---|---|---|
| 1 | HELLO | Both | Starts the connection. Name, preferred netcode, random number that decides the coordinator (role_nonce), 1P/2P side preference, whether spectators are accepted, whether the host-selection method is used, build identification, ephemeral public key, NAT type, D for rollback |
| 2 | HELLO_ACK | Both | Reply to HELLO, including the sender's public key and the public key of the HELLO it answers |
| 10 | AGREE | Coordinator → peer (the peer echoes the same content back) | Fixed 14 bytes. The host's 1P/2P side, netcode, delay (or D), which player is the host, and the upstream bandwidth and NAT type of both players used to decide |
| 3 | INPUT | Both | seg, ACK (the next apply_frame needed from the peer), first apply_frame, inputs (up to 32), delay change schedule, timestamps for measuring the round trip (own send time, plus the send time of the last INPUT received from the peer and how long it was held) |
| 4 | CHECK | Both | Sync check (3-6) |
| 8 / 9 | PING / PONG | Both | Liveness and RTT measurement (once per second) |
| 11 | SELECT | Both | Selection results |
| 16 | MENU | Both | Input on the selection screens, and cursor positions |
| 17 / 18 | STEP_REQ / STEP | Both | Request for a screen-changing key press, and the order decided by the host |
| 20 | READY | Both | "妖怪 対 妖怪" has been selected |
| 21 | HOST_STATE | Host → guest | Display-only values (such as whether auto is on) |
| 22 | PROBE | Both (before the connection only) | A 1200-byte packet for measuring upstream bandwidth, sent 10 times back to back. The body is a sequence number (0 to 9) and zero padding |
| 23 | PROBE_RESULT | Non-coordinator → coordinator (before the connection only) | The upstream bandwidth of the coordinator, estimated from the PROBE train (B/s; 0 means it could not be measured) |
| 15 | BYE | Both | End (finished, disconnected, desync, cancelled) |
| 13 | SPECTATE_JOIN | Spectator → host or relay | Request to spectate. Name, fast-forward speed (updates per drawn frame, derived from `ff_fps`), build identification, public key, relay fields (public key for relaying, NAT type, number of parent changes (epoch), record number to resume from, candidate addresses) |
| 14 | SPECTATE_STREAM | Host or relay → spectator | Spectator records (up to 16). To a spectator that has not acknowledged yet, also a cookie (8 bytes) |
| 19 | SPECTATE_ACK | Spectator → host or relay | What was received (end of the contiguous range, plus a bitmap of up to 511 records after it), relay status (number of descendants, and "do not introduce"), number of the last admission request received, and the cookie (echoed unchanged if the last STREAM received carried one) |
| 24 | SPECTATE_INTRO | Host → spectator | Introduction of a relay. The spectator's nonce and epoch, the relay's public key for relaying, the relay's candidate addresses |
| 25 | SPECTATE_ADMIT | Host → relay | Request to admit a child. Request number, number of the record where the child starts, the child's nonce, epoch, public key and candidate addresses |
| 26 | SPECTATE_REHOME | Relay → child | No body. The relay tells its children that it will no longer send them records, so they should go back to the original host |
| 27 | SPECTATE_MEASURE | Host → spectator | A request to measure upstream bandwidth. The request number |
| 28 | SPECTATE_PAIR | Spectator → host | A packet of exactly 1200 bytes used to measure upstream bandwidth (one of a pair). Measurement request number, pair number, position in the pair |

When both sides announce in HELLO that they use the host-selection method, the host is decided in this order:

1. **NAT type**: If only one side is of a type its peer cannot reach (symmetric NAT without UPnP), the other side is the host. If either side's type is unknown, this step does not decide.
2. **Upstream bandwidth**: If one side has at least 1.25 times the bandwidth of the other, the side with more bandwidth is the host. The bandwidth is estimated as follows.
   - After receiving the peer's HELLO, each side sends 10 PROBE packets back to back to the source of that HELLO.
   - The receiver takes the difference between the smallest and largest sequence numbers that arrived × 1200 bytes, and divides it by the difference between the arrival times of those two packets. The result is the peer's upstream bandwidth.
   - At most 4 PROBE trains (`host_pick::MAX_PROBE_TRAINS`) are sent per connection (including restarts of the handshake). Beyond that, the host is decided without comparing bandwidth.
   - To a HELLO from a source that is not among the connection code's candidates, at most 1 train is sent per connection (it does not count toward the trains sent to the real peer).

   The number of trains is limited because a PROBE is large, at 1200 bytes. Without a limit, someone could resend a captured HELLO with a spoofed source and make the tool send a large number of PROBEs to another PC.
3. **role_nonce**: If neither step decides, the side with the larger role_nonce (the coordinator) is the host.

The non-coordinator returns its estimate to the coordinator in PROBE_RESULT.
The coordinator sends its decision in AGREE, together with both estimates and both NAT types.
The non-coordinator verifies it with the same formula and drops the AGREE if it does not match.
LAN connections do not use this method. The waiting side is given the larger role_nonce, so it becomes the host.

After connecting, liveness is checked with PING/PONG once per second.
If nothing arrives for 60 seconds, the tool treats the peer as lost and ends the connection.

### 4-3. Encryption and authentication

The tool does not implement its own cryptography; it uses crates from RustCrypto and `x25519-dalek` (`src/core/src/auth.rs`, `src/core/src/seal.rs`).

1. The side that starts the connection generates a 16-byte random secret and passes it to the peer inside the connection code (5-1).
2. Both sides derive a per-connection key K from the secret.
3. Both sides exchange ephemeral X25519 public keys. The key-exchange packets and PROBE (HELLO, HELLO_ACK, SPECTATE_JOIN, PROBE) are not encrypted; they carry an HMAC tag made with K at the end. Without the secret, nobody can create or modify these packets.
4. Every other packet is encrypted with keys derived from the ephemeral keys.

```
K        = HMAC-SHA256(key = secret, msg = "HGRT v0 auth" || session_id)
tag      = first 16 bytes of HMAC-SHA256(K, header || body)        (HELLO, HELLO_ACK, SPECTATE_JOIN, PROBE)

shared   = X25519(own private key, peer public key)
64 bytes = HKDF-SHA256(ikm = shared, salt = K,
                       info = "HGRT v5 keys" || session_id || first public key || second public key || DLL hash)
           first 32 bytes = key for "first → second", last 32 bytes = key for "second → first"
packet   = header (12 bytes) || nonce field (8 bytes) || encrypted body || tag (16 bytes)   (ChaCha20-Poly1305; the header is associated data (AAD))
nonce    = 4 zero bytes || sender id (1 byte) || sequence number (7 bytes)
```

`||` means concatenation; session_id and the sequence number are little-endian.
The DLL hash is the SHA-256 (32 bytes) of your own `HiganRTool.dll` file, and only released builds append it (4-4).

- **Ephemeral keys**: For each connection, a new X25519 private key is generated from the OS random number generator, and the public keys are exchanged in HELLO / HELLO_ACK.
  "First" is the side with the larger HELLO random number for a match. For spectating, it is the side that sends records to the spectator (the host, or a relay).
- **No nonce reuse**: The sender id is fixed per sending thread. Each sender's sequence number counts up from 0 and is never reset. So the same nonce is never used twice with the same key.
- **Weak public keys**: If a received public key would make the shared secret zero, no keys are derived.
- **Recognizing replies to old HELLOs**: The ephemeral key is generated again whenever the connection handshake is restarted.
  HELLO_ACK carries the public key of the HELLO it answers.
  The receiver compares it with its own current public key and recognizes replies to HELLOs from before the restart (including ones that were captured and replayed).
  Such replies do not select a path, and their source address is not added to the candidates.

Because the keys are ephemeral, recorded traffic cannot be decrypted even if the secret or the connection code leaks later (forward secrecy).
Spectating uses the same scheme, with separate keys for each spectator.
The key between a relay and its child is derived with the same formula from a throwaway key the relay generates and the child's key, so it differs from the key between the host and the relay (7-4).

**What this does not protect against**:

- If someone who has seen the starting side's connection code (which contains the secret) can get onto the network path, a man-in-the-middle (MITM) attack cannot be prevented. In room matches the code passes through the room server, so the same applies to whoever operates the server. Someone who has seen the code still cannot decrypt traffic that was recorded earlier.
- HELLO, HELLO_ACK and SPECTATE_JOIN are not encrypted, so names, build identifications and public keys can be read on the path. The content of a connection code (name, candidate IP addresses and ports) is not encrypted either; it is only base64url-encoded.
- Because players connect directly, your opponent and spectators can see your global IP address.
- A spectator acting as a relay handles the relayed records in decrypted form.
  The records include both players' inputs, names and selection results.
  A relay and its child spectators can see each other's global IP addresses, and the relay can also see the child's spectator name.

### 4-4. Version and build number

- **Protocol version** (currently 10; `wire::PROTO_VER`): Carried in the header, in HELLO and at the start of the connection code. A peer with a different version is refused before connecting, as "the peer's version is different", after its tag has been verified. There is no backward compatibility.
- **Build number** (`update::BUILD_NUMBER`): An increasing number assigned to each released zip. It is used for the automatic update comparison and the replay mark. Your own builds get 0.
- **Build identification** (`update::wire_build()`): The 32-bit value presented when connecting. The upper 24 bits are the build number, and the lower 8 bits are the first byte of `SHA-256("HiganRTool wire build v1\n" || build number (4 bytes, little-endian) || DLL hash)`.
  It is carried in connection codes, HELLO, SPECTATE_JOIN and the room server paths, and a mismatch is refused before a single packet is encrypted.
  Synchronization exchanges only inputs, so it works only when both players run the same code.
  The DLL hash is computed once at startup from the file of the loaded DLL.
- **Mixing into the keys**: Released builds append the whole DLL hash (32 bytes) to the info of the key derivation (4-3).
  Even if two build identifications happen to match (the lower 8 bits match with probability 1/256), different DLL files give different keys, the encrypted packets cannot be decrypted, and the connection times out.
- **Your own builds** (number 0): The build identification stays 0 and the hash is not mixed into the keys. They connect only with other number-0 builds.
  If you distribute a modified build, set a number (below 2^24) with the `HIGANR_BUILD_NUMBER` environment variable at build time. Then only people using the same files connect to each other (see "12. Building and testing" and the additional terms in `LICENSE`).
- **What this cannot prevent**: The identification and the keys are computed and presented by each player's own PC, so a build that rewrites the computation to present the values of an official release cannot be stopped technically. This is prohibited by the additional terms in `LICENSE`.


## 5. Connecting

### 5-1. Connection codes

A connection code is a string that carries everything needed to connect (`src/core/src/code.rs`).
In room matches the room server passes it along; with the connection code method, the players copy and send it to each other.

- **Starting side's code**: Made by the side that starts the connection. It contains the version, build identification, kind, session_id, expiry, name, **16-byte secret**, network type flags, and candidate addresses (up to 8). It ends with a checksum (the first 4 bytes of a SHA-256) to catch copy errors.
- **Reply code**: Made by the side that received the starting side's code (the replying side). It has no secret and ends with the first 16 bytes of `HMAC-SHA256(K, body)`. A third party who does not know the secret cannot forge a reply code to substitute the candidates.
- **Spectating code**: Made by the match host. It has the same layout as the starting side's code, and carries a secret generated separately from the match and the host's public key for spectating. The spectator's reply code to it has the same layout as a match reply code.

The text is base64url (without `=`).
Codes expire after 30 minutes (for how the expiry of a watch code pasted by the player is handled, see 7-2).
A spectator's reply code uses the expiry of the spectating code it answers, unchanged (the value from the host's clock when the host posted that code). The host checks it against its own clock, so a spectator's clock being off does not make the reply code expire.
Codes are read in the order "characters → length → version → kind → checksum or tag → build identification → content → expiry", so that copy errors, version mismatches and expired codes are reported without being confused with one another.

### 5-2. Candidate addresses and STUN

A connection code lists the addresses where you might be reachable (candidates):

- **IPv6**: The address, if the OS's default source address is a globally routable IPv6 address (2000::/3).
- **LAN**: The address of the receiving socket.
- **External IPv4**: The address seen by a STUN Binding Request.

They are tried in the order IPv6 → LAN → external IPv4.
The shipped settings use two STUN servers (public STUN servers from Cloudflare and Google).
The second one is used only to detect a NAT that changes the external port per destination (symmetric NAT), by querying from the same port and comparing the port seen by the two servers.
The result goes into the code's network type flags and is used to choose the message shown when a connection fails.

Until the connection is made, the tool sends a Binding Request again every 15 seconds from the receiving socket to the first STUN server (`KEEP_INTERVAL_MS`; `src/core/src/stun.rs`, `src/dll/src/net_udp.rs`).
Without traffic, the router discards the external port it assigned, and the port written in the connection code can no longer be reached.
While the host is accepting spectators, this continues after the match connection is made too (7-2).

### 5-3. UPnP

While waiting and during a match, the tool asks the home router through UPnP (IGD) for a UDP port mapping for the receiving port (`src/core/src/upnp.rs`, `src/dll/src/upnp.rs`).

- It discovers the router with SSDP and sends `AddPortMapping` to WANIPConnection or WANPPPConnection. The lease is one hour, and the mapping is removed with `DeletePortMapping` when done.
- It only reads `http://` URLs that point to an IPv4 address inside the LAN. Even if a device's reply points to an outside address, nothing is sent outside.
- The mapped port is added as a candidate only if the router's external address matches the address seen by STUN (otherwise it assumes double NAT and removes the mapping).
- A spectator who can act as a relay (`[spectate] relay = 1` and joined through the spectating room) also asks for a mapping of its receiving port when spectating starts.
  It starts spectating without waiting for the result. Whether the mapping succeeded is used when the host judges the NAT type while choosing relays (7-4).
- You can turn it off with `upnp = off` in `HiganRTool.ini`.

### 5-4. Hole punching

Both players send HELLO to every candidate of the other every 20 ms.
A NAT lets in replies from addresses it has sent to, so when both sides send at the same time, a path opens.
The first path that gets a reply is used. If nothing connects within 10 seconds, the handshake is restarted and the attempt continues.

- **Sources that are not candidates**: A HELLO with a valid tag can arrive from an address that is not a candidate in the connection code. Either the router rewrote the peer's port, or someone else resent a captured HELLO.
  The HELLO alone does not show which one it is, so the tool does the following.
  1. For each such packet, it returns one HELLO to that address. If it is the coordinator and its destination is not decided yet, it also returns an AGREE. It does not send HELLO there every 20 ms, and it does not return HELLO_ACK.
  2. When that address returns a HELLO_ACK (4-3) to a HELLO sent in the current handshake, the address is added to the "learned candidates" (up to 4; `candidate::MAX_LEARNED`). The same happens when an AGREE encrypted with the current connection's keys arrives from it.

  With a peer whose router rewrites the port, this single answer is enough to connect in the usual number of round trips.
- **Candidates come first**: If the peer is at a candidate in the connection code, someone who resends a captured reply from another address cannot point the match path at that address (for the cases this does not cover, see 11-3).
  - While the peer's HELLO is arriving from a candidate in the connection code, a reply (HELLO_ACK, AGREE) from a learned candidate does not select the path.
  - Even after a learned candidate was selected as the path, if a reply arrives from a candidate in the connection code before the connection is made, the path is switched to that candidate (`Paths::heard_back`, `Paths::prefer_code`; `src/core/src/candidate.rs`).
  - After the connection is made, the path does not change.
- **Receiving after the connection**: Once connected, the receive thread drops the following packets before they reach the game thread (`match_datagram` in `src/dll/src/net_udp.rs`).
  - Packets whose source is neither a candidate in the connection code nor a learned candidate
  - Packets with a different session_id

  This keeps a flood of packets from someone else from pushing out the opponent's packets.

### 5-5. Pairs that cannot connect

- Both players are behind symmetric NATs, and neither can open a port (no UPnP).
- A network that does not pass UDP.

There is no relay server (such as TURN).
A relay would add latency and make a server carry match traffic.

### 5-6. LAN

In a LAN match, the connection code is passed over UDP on the LAN instead of through the room server (`src/core/src/lan_proto.rs`, `src/dll/src/lan_link.rs`).
The joining side sends a request to the host, and the host returns the connection code.
The requests are packets of a separate format starting with `HGLN`, on a socket separate from the game traffic (`HGRT`).
The content of the code and the connection that follows (4, 5-4) are the same.

- **Listening sockets**: The host opens a listening socket for each of its LAN addresses (the default port is 17723; `lan_addr::DEFAULT_PORT`).
  It reads only requests whose source is in the LAN range (private and link-local addresses; on a socket for a VPN virtual LAN, that VPN's network).
  It is not narrowed to the host's own subnet, so a peer on another subnet connected through a router is accepted too.
  The opponent is the first one to arrive.
- **Replies**: A reply to a request (connection code, watch code, refusal) is sent from the socket that received the request.
- **How much is read**: At most 256 packets (`RECV_PER_POLL`) are read from one socket per pass, and the stop signal is checked between sockets.
  This keeps a pass from never ending when a flood of requests arrives.
- **Watch code**: While a match is set, the host answers spectators' requests with the watch code.
  It answers the same IP at most once per 2 seconds (`lan_proto::WATCH_PER_IP_MS`) and at most 4 times per second for the whole host (`WATCH_PER_SEC`), and remembers up to 16 IPs.
  Requests beyond that get no answer.
  A watch code is larger than the request, so this limits how many watch codes someone who spoofs the source of requests can make the host send to another PC.
  A spectator resends its request every 500 ms and gives up after 10 seconds, so a single lost answer is still in time.
- **What this does not protect against**: The secret in the connection code crosses the LAN in plaintext.
  Someone on the same LAN who only reads packets cannot read the match (it is encrypted with the ephemeral keys of 4-3).
  Someone who can send packets can use a captured secret to cut in to the host before the real opponent.
  The LAN request itself has no authentication.
  The design trusts the LAN of the venue.


## 6. Room server

### 6-1. Endpoints

Clients connect with WebSocket over HTTPS (`wss://`).
Room matches, the room-name list, random matches and the spectator list all run on Durable Objects.

| Path | Durable Object | Purpose |
|---|---|---|
| `/v0/rooms/<room name>` | `Room` (one per room name) | Relays connection codes between two players |
| `/v0/lobby/<build identification>/<room name>` | `Lobby` (one per build identification and room name) | Room-name list (waiting players and pairs in a match; 6-3) |
| `/v0/random/<build identification>` | `RandomQueue` (one per build identification) | Random-match queue |
| `/v0/watch/<build identification>/post` / `view` | `WatchList` (one per build identification) | List of random matches in progress (posting side / viewing side) |
| `/update/manifest`, `/update/files/<name>` | None | Returns the update manifest; 302 redirect to the files |

Rate limiting uses a separate `ConnectLimiter` (one per IP).

### 6-2. Room match

A room is where two people exchange connection codes.
A room holds at most two people. The first to enter becomes the room's host and the second becomes the room's guest.

For a room match, the client opens the list of 6-3 with the room name you entered.
The room it actually enters has a room name assigned by the server (`r.` + 120 random bits as 30 hex digits).
Clients of v1.2.1 or earlier enter the room with the entered name directly (that path is kept).

```mermaid
sequenceDiagram
  participant A as First to enter (room's host)
  participant S as Room server (Room)
  participant B as Second to enter (room's guest)
  A->>S: Enter the room over WebSocket
  A->>S: offer (starting side's connection code)
  B->>S: Enter the room over WebSocket
  S->>B: peer (A's code, seat ticket)
  S->>A: matched (seat ticket)
  B->>S: answer (reply code from the replying side)
  S->>A: peer (B's code)
  Note over A,B: Both keep their room connections open during the match (the room stays in use)
  A->>B: HELLO over UDP (hole punching)
  B->>A: HELLO over UDP (hole punching)
  Note over A,B: From here on, direct UDP (encrypted)
```

The room's host / guest (the side that makes the code / the side that replies) is not the same thing as the match's host / guest (decided by the host-selection method in 4-2).

- **Room names**: 1 to 32 characters.
  - The client accepts only the ASCII characters 0x20 to 0x7E except `` ` ``, `;` and `/`, and removes surrounding spaces.
  - It refuses names starting with `w.`, `q.` or `r.`. These are used for spectating rooms (`w.`) and for the names assigned by random matches (`q.`) and the room-name list (`r.`).
  - The server applies NFKC, trims surrounding whitespace and lowercases the name before looking up the room. Names that differ only in case are the same room.
- **Timeouts**: 10 minutes from when the first person enters. Once the room's guest has arrived, the answer must come within 1 minute. When a room times out, the client enters again automatically. After the match is made, the room no longer times out.
- **Keepalive**: The client sends a ping every 30 seconds. The server answers it automatically without waking the hibernating Durable Object.
  After the match is made, the server judges whether a connection is alive by the time of its last automatic answer.
  An alarm every 5 minutes closes any connection for which this time is older than 90 seconds, closes the other person's connection too, and frees the room.
- **Room in use**: When the room's host receives the guest's code, the match is made. After that, both players keep their WebSocket to the room open for the whole match and send only pings.
  If the room were freed, another pair could make a match under the same room name and compete for the seat in the spectating room.
  - The players close the connection when they return to the title screen, stop netplay, or their connection to the opponent ends.
  - While two people are in a room (before or after the match is made), a third person who tries to enter is refused with 409 `room_in_use`. When two players pick the same waiting row in the list, the later one is refused this way and the client goes back to the list (clients of v1.2.1 or earlier show "This room name is in use.").
  - If either player leaves after the match is made, the server closes the other player's connection too and frees the room.
  - If the server closes the connection after the match is made, the match simply goes on. The client does not enter the room again (the room name then becomes free; see 11-3).
  - A spectating room (7-2) is handled differently: it closes both connections once the spectator has sent its reply. A third person is refused with 409 `room_full`.
- **Seat ticket**: A ticket for entering a spectating room as the host ("Seat in the spectating room" in 7-2). When the two players first meet, the server gives it to the room's host in `matched` and to the room's guest in `peer`.
  The server gives no ticket if it has no secret key (`SEAT_KEY`) or if the key is shorter than 32 characters (`SEAT_KEY_MIN_CHARS`).
  The match is made even without a ticket; only spectating becomes unavailable.

### 6-3. Room-name list

For room matches, this list shows the players waiting and the pairs in a match under the same room name (`src/server/src/lobby.ts`).

- There is one Durable Object per pair of build identification and normalized room name (normalized as in 6-2). Players on other builds are not shown.
  A normalized name starting with `w.`, `q.` or `r.` is refused with 400 `bad_room_name`.
- As soon as the connection opens, the whole list arrives, and the whole list is sent again whenever it changes (at most once per second). A connection that sends nothing only views the list.
- If the first message is one of the following, the connection becomes a listed entry (and no longer receives the list).
  - **create** (one waiting entry): The server returns an assigned room name (`r.` + 120 random bits as 30 hex digits). The creator enters the room of 6-2 with that name, waits, and keeps this connection open too.
  - **post** (one entry in a match): After the match is made, the match host sends it on a separate connection. It carries the same fields as the post in 6-5 (assigned room name, both names, netcode, delay, spectator count and limit, seat ticket) plus whether spectating is allowed (`watch`).
    The server checks the format of the assigned room name and the ticket, derives the spectating room name itself, and lists it (as in 6-5). A waiting entry with the same assigned room name is removed.
    Pairs that do not allow spectating are also listed, and appear greyed out as "No spectators".
- Rows are ordered waiting (by arrival), then in a match (by arrival).
  - Waiting row: the name and the assigned room name.
  - Match row: both names, the spectating room name, whether spectating is allowed, the spectator count and limit, the netcode and the delay. It never shows the assigned room name or the ticket.
- A player who picks a waiting row enters the room with the assigned room name as the room's guest. A player who picks a match row enters the spectating room as a spectator (7-2). Two waiting players are never paired.
- If the first list the client receives is empty, it sends create at once and waits. When the waiting room times out (10 minutes), the client starts again from create (with a new assigned room name).
- A list holds up to 20 entries (waiting and in a match together; `LOBBY_MAX_TOTAL`), and up to 2 from one IP (IPv6 /64; `LOBBY_MAX_PER_KEY`). Beyond that the connection is closed with 4429 `list_full`.
- Viewing connections are limited to 50 per list (`LOBBY_VIEW_MAX_TOTAL`) and 3 per IP (`LOBBY_VIEW_MAX_PER_KEY`). A fourth from the same IP closes that IP's oldest connection, and a new connection beyond 50 is refused with 409.
  The server closes a viewing connection with 4408 `expired` 10 minutes after it was made (`LOBBY_VIEW_TTL_MS`). The client enters again without changing the screen.
- If nothing (pings included) arrives from a listed connection for 100 seconds (`WATCH_STALE_MS`), the server closes the connection and removes the entry from the list.

### 6-4. Random match

- There is one queue per build identification, so players on different builds are never paired.
- Players are paired two at a time in order of arrival. Each pair gets a new room name (`q.` + 120 random bits as 30 hex digits), sent to both, and the queue connection is closed.
- The two players then enter the room of 6-2 with that room name, and from there it works like a room match. An assigned room times out after 1 minute.
- Assigned room names never collide with names typed by people (the client refuses names starting with `w.`, `q.` or `r.`). They are random, so they cannot be guessed either.
- A player can stay in the queue for 10 minutes; after that, the client re-enters automatically.

### 6-5. Spectator list

This is the list of random matches in progress.

- The list is posted by the match host of a random match, and only when both players have `[spectate] enable = 1`. The guest's setting reaches the host as one bit in the first packet of the connection (HELLO).
- The host sends the assigned room name, both names, the netcode, the delay, the number and limit of spectators, and the seat ticket (6-2) to the server.
- The server checks the format of the assigned room name and derives the spectating room name itself (`w.` + the first 8 bytes of the SHA-256 of the assigned room name, in hex). The server does not keep the assigned room name and never lists it. The posting side cannot specify a spectating room name, so spectating rooms for room matches never appear in this list.
- The post is refused unless the ticket is for that spectating room name, has a valid signature and has not expired. Someone without a ticket cannot post.
  A ticket only shows that two connections met in the room with that name, so a ticket made with one's own two connections can be posted as well (11-3).
- When the posting side's connection closes, the entry is removed.
- The list holds up to 100 entries in total and up to 2 per IP address (per /64 for IPv6).
- The server sends the whole list to viewers when they open it, and sends the whole list again whenever it changes (at most once per second).
- Viewing connections are limited to 500 in total (`WATCH_VIEW_MAX_TOTAL`) and 3 per IP address (per /64 for IPv6; `WATCH_VIEW_MAX_PER_KEY`) (`src/server/src/rules.ts`, `src/server/src/watch_list.ts`).
  When a 4th one arrives from the same IP, the oldest connection of that IP is closed.
  A new connection beyond 500 in total is refused with 409.
- The server closes a viewing connection with 4408 10 minutes after it was made (`WATCH_VIEW_TTL_MS`).
  The client enters again without changing the screen.

### 6-6. What the server does not record

The room server holds only the values it needs while a connection is open, and does not keep them afterwards.

- State is kept only in values attached to WebSocket connections (attachments); nothing is written to storage except timeout alarms. A connection code disappears when its connection closes.
- The Worker code writes nothing to the logs (no room names, connection codes or IP addresses). The only exception is one fixed line when the rate limiter itself fails.
- The rate limiter keys on the IPv4 address or the IPv6 /64 and keeps only the times of connections in the last 60 seconds. They are deleted 60 seconds after the last connection.
- List entries (names and so on) are kept only while the posting side stays connected.
- Seat tickets are neither stored nor logged. The connection of a host that entered a spectating room keeps only the issue time of its ticket.

Match traffic does not go through the server and is encrypted, so the server cannot read the match (see also "What this does not protect against" in 4-3).

### 6-7. Rate limits

Each IP address (IPv6 /64) can connect up to 30 times per 60 seconds (counted over the last 60 seconds).
Beyond that the server returns 429 with `Retry-After: 60`.
Before that, a coarse limit of 120 per 60 seconds is applied with Cloudflare rate limiting. This keeps abuse from using up the number of requests that Durable Objects can take per day.
A message is limited to 2048 bytes and a connection code to 1024 characters; beyond that, the connection is closed without reading the content.


## 7. Spectating

In spectating, the match host sends the match input to the spectators, and the game on each spectator's PC reproduces the same match from that input.
No video is sent.

### 7-1. How spectating works

This section uses the following terms.

- **Host**: The match host (4-2). Only the host creates spectator records. It is called the "original host" where it needs to be told apart from a relay.
- **Record**: One item that the host has decided to use in the match. The kinds are selection screen input, selection results, match input, names, match status, verification, and the end. The host puts records in order under a single sequence number and sends them.
- **Relay / child**: A relay is a spectator that sends the records it received from the host to other spectators. A child is a spectator that receives them from a relay.
- **Slot**: Where the host or a relay keeps the destination, keys and ACK state for one spectator.

Room matches and random matches proceed in this order.

1. When the match is made, the host enters the spectating room, posts a spectating code and waits for spectators (7-2).
2. A spectator picks a match row in the list, enters the spectating room and receives the spectating code. It returns a reply code carrying its own candidate addresses to the host through the room.
3. The host sends short packets to the spectator's candidates for hole punching, and the spectator sends SPECTATE_JOIN to the host.
4. The host derives the keys shared with the spectator, and either serves it directly or introduces a relay (7-4).
5. The host or the relay sends records in SPECTATE_STREAM. The spectator reports what it has received in SPECTATE_ACK (7-3).
6. The spectator gives the received records to its local game. If it joined mid-match, it catches up in fast-forward (7-6).

In a connection-code match, a watch code from the host is used instead of the spectating room (7-2).
In a LAN match, the spectator gets the watch code through the LAN request (5-6).

To limit the effect on the two players, the tool does the following.

- The host's receive thread sends the packets to spectators. The game thread only writes once to a ring buffer.
- Traffic of the guest and traffic between the two players do not increase.
- The host is the player who is easier to punch through to and has more upstream bandwidth (4-2).
- When the round trip of the match grows, traffic to spectators is reduced (7-5).

**Limit**: Up to 10 spectators.
Descendants of a relay, and spectators that have been introduced and are awaiting a reply, are counted too.

The host sends a spectator that has caught up one packet per frame (60 packets a second).
When the host serves one spectator directly, its upload is about 3 KB/s of UDP payload (about 4.6 KB/s including IPv4 headers; an estimate).

### 7-2. How spectators join

- **Spectating room**: The room name is `w.` + the first 8 bytes of the SHA-256 of the name of the room the two players entered, in hex. For a room match, it is derived from the assigned room name.
  The host enters as the room's host and leaves a spectating code there.
  A spectator enters as the room's guest from a match row in a list (6-3 for room matches, 6-5 for random matches).
  The room closes when the exchange with one spectator is done, so the host enters again for each spectator.
- **Seat in the spectating room**: A seat ticket (6-2) is needed to enter a spectating room as the host (`src/server/src/ticket.ts`).
  This prevents someone who only knows the room name from posing as the host and handing out a fake spectating code.
  - **Ticket format**: A string of the form `<issue UNIX seconds>.<expiry UNIX seconds>.<MAC>`. It is sent in the URL query (`ticket=`).
    The MAC is HMAC-SHA256 with the server's secret key (the Worker secret `SEAT_KEY`).
    The signed text is a fixed string that states the purpose, the spectating room name, the issue time and the expiry.
    The client carries the ticket without reading it.
  - **Expiry**: 24 hours after it is issued. The same ticket is reused for the whole match (because the host enters again for each spectator).
  - **When it is refused**: A connection without a ticket, or with an expired one, is refused with 409 if the room is empty (spectators keep entering again every 12 seconds to wait).
    A ticket whose format or signature is wrong (including a ticket for another room) is refused with 400 `bad_ticket`. Entering again would not change that, so the host stops entering.
  - **Handing over the seat**: When a host arrives with a ticket issued later than that of the seated host, the server closes the connections of the previous host and its spectator, and gives the seat to the new host.
    A match made later in the same room takes priority, so nobody can hold the seat in advance with an older ticket.
    A match room stays in use during the match (6-2). So another match can be made in the same room only after the first two players have left it, or after their connection to the room has dropped during the match (11-3).
    A host that has given up its seat enters again every 5 minutes to check whether the seat is free.
  - **Wait for the reply**: A spectator has 10 seconds from receiving the spectating code to send its reply.
    If a spectator leaves without replying or runs out of time, the server does not close the host's connection. It hands the same code to the next spectator.
  - **Without a ticket**: If the server has no secret key, or is an older server that gives no tickets, the host neither enters the spectating room nor posts to the list. The match goes on.
  - **What this does not protect against**: Someone who knows the room name and uses a modified client to make their own match in the same room after the real match can take the seat with a newer ticket.
    The match opponent also holds a ticket, so the opponent taking the seat cannot be prevented either (the same as for a random match).
- **Watch code**: A match connected with connection codes has no room name, so it has no spectating room either.
  Instead, the host copies a watch code with Ctrl+C, and the spectator pastes it with "Paste watch code".
  The spectator connects directly to the host without going through the room server.
  The host does no hole punching, so the spectator cannot connect unless the host's port can be reached from outside.
  A watch code carries a 30-minute expiry, but the host does not check it when it receives a JOIN.
  The spectator's side also tries an expired code, so it can connect for as long as the host stays connected to the same opponent.
  This lets people spectate even when the clocks of the two PCs disagree.
- **Deadline for the spectating connection**: A spectator that joins through a room gives up, as unable to connect, if no STREAM arrives from the host within 30 seconds (`LINK_TIMEOUT_MS`; `src/dll/src/spectate_join.rs`) after it sends its reply.
  The 30 seconds count from the first reply and are not extended when the spectating code is received again.
  For a spectator that joins with a watch code, the deadline is 10 seconds (`CODE_LINK_TIMEOUT_MS`) from when it starts sending JOIN.
- **Refusing**: If either player has `[spectate] enable = 0`, no kind of match accepts spectators.
  - Random match: The match is not listed.
  - Room match: The host enters the spectating room (taking the seat with the ticket, as in "Seat in the spectating room" above) and tells the server that it refuses spectators. The server closes the spectator's connection with close code 4403, so the spectator learns of the refusal right away.
  - Connection code: No watch code is made.
  - LAN: The host returns a refusal to the spectator (reason `WatchOff`).
- **Re-querying STUN**: While the host is accepting spectators, it sends a Binding Request again every 15 seconds from the receiving socket to the same STUN server, even after the match connection is made (only when the destination is IPv4; `src/dll/src/net_udp.rs`).
  "While the host is accepting spectators" means while it waits for spectators in the spectating room, and while it hosts a match in which both players allow spectating.
  When the match is connected over IPv6, the host's IPv4 port mapping is thought to lapse, which would make the port in the spectating code stale (an estimate).
  When the external address or port changes, the host rebuilds the spectating code.
  - If nobody has received the posted code, the host enters the spectating room again and posts the new code.
  - If a spectator has received it, the host stays in the seat until that spectator's reply wait (10 seconds) plus 5 seconds has passed. If it is still seated after that, it enters again.

### 7-3. Sending records

- **Sending and ACKs**: The host sends records in the order they are decided.
  The spectator reports what it has received in an ACK to the host (or, if it is a child, to its relay).
  The host resends only the records that have not arrived (the resend interval is based on the RTT).
- **Send window**: For each spectator, the host may send only up to 512 records (`SEND_WINDOW`) past the end of what that spectator has received contiguously.
  This is enough to carry the maximum fast-forward speed (about 1,000 records per second) without a gap, even on a line with a 300 ms round trip.
  The width of the bitmap that reports what was received (sack) is matched to it, at up to 511 records (4-2).
- **Cookie**: This limits how many spectator records someone can have sent to a third party by spoofing the source of a JOIN. Someone who spoofs the source never receives the STREAM, so they cannot return the cookie.
  1. The host makes an unguessable 8-byte value (the cookie) for each spectator, and includes it in STREAMs to a spectator whose ACK it has not received yet.
  2. The spectator echoes the cookie it received in its next ACK.
  3. The host sends the following records only after it receives an ACK with the matching cookie.

  Until then, the host sends that spectator only the first packet and a keepalive (ping) every 100 ms.
  If no ACK arrives within 3 seconds (`UNACKED_MS`), it drops the spectator.
  An ACK with a wrong cookie is dropped.
  The cookie is the first 8 bytes of an HMAC-SHA256 with a key derived from the host's key seed, so even someone holding the spectating code cannot make it.
  A relay does the same toward its children.
- **Whether a slot is alive**: The host and relays judge whether a spectator's slot is alive by the time the last encrypted ACK arrived (`src/core/src/spectate.rs`).
  A plaintext JOIN can be resent by anyone who captured it, so it is not used for this.
  - A spectator whose ACK does not arrive for 10 seconds (`SILENT_MS`) is dropped.
  - A slot that has received an ACK within 3 seconds (`REJOIN_MS`) is not replaced by another spectator (a JOIN with a different nonce or public key).
  - The same spectator (nonce and public key) can have at most 2 slots, for its IPv4 and IPv6 paths.

### 7-4. Relaying between spectators

- **Relay tree**: In room matches and random matches (spectating through the spectating room), spectators relay records to each other (`src/core/src/spectate/tree.rs`).
  This reduces the host's upload as spectators increase.
  - The host makes spectators that have high upstream bandwidth and can accept incoming connections into relays.
  - There are at most 2 relays (`RELAYS`), and each serves at most 4 children (`RELAY_CHILDREN`).
  - The host sends spectators who arrive later to a relay with room. Basically, the host sends directly only to the 2 relays.
  - Spectators that cannot be sent to a relay (low upstream bandwidth, cannot accept connections, the relays are full, and so on) are served directly by the host, within the total of 10.

  The following spectators do not become relays.
  - Spectators with `[spectate] relay = 0` (the default is 1)
  - Spectators who joined with the watch code of a connection-code match or a LAN match (the host sends to them directly)

  A spectator who can become a relay allocates a ring buffer of the same size as the host's (262,144 records, about 9.4 MB) when spectating starts.
- **Choosing relays**: When the host sends a new spectator to a relay and there are fewer than 2 relays, it chooses relays from the spectators it serves directly, in order of highest upstream bandwidth.
  A spectator is chosen only if it meets all of the following.
  - Its JOIN carries a public key for relaying (`relay = 1`).
  - Its NAT type is one that the other side can reach.
    A spectator behind a symmetric NAT without UPnP, or whose type is unknown, is not chosen.
  - Its upstream estimate is at least 27,880 B/s (about 0.22 Mbps).
    This is enough to send catch-up traffic to 4 children at the default fast-forward limit (8x).
  - It has not answered "do not introduce" in its ACK.
- **Upstream estimate**: Only while there are too few relays, the host measures the upstream bandwidth of spectators, one at a time (`src/core/src/spectate/uplink.rs`).
  1. The host sends the spectator a measurement request (SPECTATE_MEASURE).
  2. The spectator sends the host 10 pairs of exactly 1200-byte packets (SPECTATE_PAIR), one pair every 100 ms.
  3. For each pair, the host derives a bandwidth from the difference between the arrival times of the two packets. If there are at least 3 usable pairs (pairs whose two packets did not arrive out of order), their median is the estimate.
  4. The host closes the measurement of that spectator 2 seconds after sending the request.

  A spectator that could not be measured gets one more request 30 seconds later (at most 2 requests).
  The spectator also ignores a request that comes less than 30 seconds after its previous measurement started.
  This prevents a modified host from sending a stream of small requests to make spectators send large amounts of traffic.
  While the round trip of the match has grown and traffic to spectators is being throttled (7-5), no measurement request is sent.
- **Introduction and admission**: A spectator always sends its JOIN to the original host first. When it becomes a child of a relay, the steps are as follows.
  1. The host derives the keys shared with the spectator, and returns an introduction of a relay (SPECTATE_INTRO) encrypted with them.
  2. At the same time, it sends the relay an admission request (SPECTATE_ADMIT).
     The request has a number, and the relay puts the number of the request it received in its ACK to the host.
     If that number does not come back, the host resends the request. A request lives for 10 seconds.
  3. The relay sends hole-punching packets to the child's candidates.
     It accepts only the child named in the request (a JOIN whose nonce, epoch and public key match).
  4. The relay puts the records received from the host into its own ring buffer with their numbers unchanged, and sends them to its children.
     It decrypts the records it receives and re-encrypts them with each child's key.
     The key shared with a child is derived from a throwaway key generated by the relay, with the same formula as in 4-3.

  A relay cannot measure the round trip of the match, so it does not throttle traffic to its children when the round trip grows (only the per-spectator limit applies; 7-5).

  The following limits keep introductions from being abused.
  - **Resending introductions**: When the same JOIN arrives again from the address of an introduced child, the host resends the introduction.
    It resends at most once per 125 ms (`CHILD_RESEND_GAP_MS`; `src/core/src/spectate/tree.rs`).
    A normal child resends its JOIN every 250 ms (`JOIN_RESEND_MS`), so every one of them can be answered.
    To JOINs from a source that is not an introduced child, the host answers at most once per 250 ms.
    The child's address is the source of its first JOIN and may not be genuine. The limit keeps down how many introductions someone can have sent to a third party by resending JOINs.
  - **Number of introductions**: A spectator accepts at most 8 introductions (`MAX_INTROS`) in the last 60 seconds (`INTRO_WINDOW_MS`).
    It does not accept introductions beyond that, and keeps receiving directly from the original host (the same goes for introductions that come after it has the "direct only" mark described below).
    A spectator sends JOINs to the relay's candidates on each introduction. Without a limit, a modified host could repeat introductions and make the spectator's PC send JOINs to a third party.
  - **Filtering candidates**: The candidates in introductions and admission requests are filtered by the class of the address (loopback, LAN, internet; `guard::reach`), not by the declared candidate kind.
    The host includes loopback and LAN addresses only when the two parties being introduced (the relay and the child) have the same public IP as seen by the host.
    Spectators and relays do not use candidates of a narrower class than the original host (loopback and LAN candidates, when the host is across the internet).
    So a relay and its child behind the same NAT go back to direct spectating after 3 seconds if the router does not support hairpin NAT.
- **Returning from the tree**: A child that can no longer receive from its relay goes back to the original host.
  - It goes back when records from the relay stop for 3 seconds (`REJOIN_MS`), or when it receives REHOME from the relay.
  - The child advances its epoch by 1 and sends JOIN to the original host again, with the number of the record to resume from (`resume_from`).
  - The host either introduces another relay or serves the spectator directly. If its ring buffer still holds the records to resume from, it sends from there.

  A child that gets no records from the relay within 3 seconds of the introduction goes back with a "direct only" mark.
  A spectator with this mark is not introduced again and receives directly from the original host.
  When the verification (7-6) mismatches, a spectator under a relay also goes back to the original host with the "direct only" mark.

  A relay sends REHOME to its children when it stops spectating, and when nothing has arrived from the host for 3 seconds.
  The host introduces no new spectators to a relay whose ACK has not arrived for 2.5 seconds.
  That relay's descendants keep being counted until the relay is removed.
- **Swapping**: At a match boundary (right after the start of a seg is appended), if the host directly serves more spectators than the 2 relays, it moves them under a relay, one spectator at a time.
  This reduces the host's upload.
  The ones moved are spectators that cannot become relays, have received everything up to that boundary, and have returned an ACK within the last 2.5 seconds.
  The next spectator is not moved until the relay receives the request or 10 seconds pass.
- **Full host and returning spectators**: When the host is full, it answers a new spectator's JOIN with BYE (cancel).
  Each answer requires computing an encryption key, so the host sends at most one per second in total.
  - A spectator that has not connected yet keeps resending JOIN while it waits, and shows on screen that the host is full when the wait times out.
  - A spectator that was connected and could not rejoin because the host was full stops spectating and shows on screen that the host is full.

  The host holds slots for children, so that they can return to the original host when a relay drops.
  - For 5 seconds after a relay is removed (`REJOIN_MS` + 2 seconds), the host keeps as many slots empty as that relay had descendants, and counts them when it judges whether it is full for new spectators.
  - A returning spectator (identified by nonce and public key) can take a held slot even when the host is full.
  - Only children that the host sent to that relay can take a held slot (the host remembers up to 32). A spectator that only claims in its JOIN to be returning does not get a slot.

### 7-5. Prioritizing the match

Traffic to spectators has a limit, so that it does not congest the match.
When the round trip of the match grows, that limit is lowered (`src/core/src/spectate_rate.rs`).

- **Limit**: The limit applies to traffic to spectators that are catching up. Normal traffic to spectators that have caught up is not counted against it.
  - Per spectator, it is the fast-forward speed × the normal record rate × 1.25 (6,970 B/s when `ff_fps` is 480, which gives 8).
    The fast-forward speed is the number of updates per drawn frame (1 to 16) that the spectator carried in JOIN.
  - In total, it is the sum of the two largest limits.

  The normal record rate is one second of records, sent packed 16 records per packet as during catch-up (697 B/s).
  It is smaller than the one-packet-per-frame traffic to a caught-up spectator (about 3 KB/s) because the per-packet header and authentication tag shrink to one sixteenth.
- **Measuring the round trip**: The round trip of the match is measured with every INPUT.
  INPUT carries its own send time, the send time of the last INPUT received from the peer, and how long that INPUT was held.
  The round trip minus the time the peer held it is one sample.
- **Growth**: The growth is the difference between the minimum round trip over the last 2 seconds and the minimum over the last 10 seconds.
  Per-packet jitter (Wi-Fi and the like) disappears in the 2-second minimum. A send queue in the upstream pushes up every sample, so it remains in the 2-second minimum. This tells jitter and congestion apart.
  The same difference is also taken with the minimum of the last 4 samples (about 67 ms), to catch a queue as it starts to form.
  Traffic to spectators only goes through the host's upstream. So the growth in the peer-to-self direction is subtracted, leaving only the time spent waiting in the host's own upstream.
- **Starting limit**: Each time traffic to spectators that are catching up starts, the total limit is first lowered to 1/4 of the host's upstream bandwidth and then raised from there.
  The host's upstream bandwidth is the value the peer measured when connecting (the PROBE train used to choose the host; 4-2).
  If it could not be measured (LAN and the like), the limit starts from the floor of 1/8.
  Without round-trip samples of the match (a relaying spectator sending to its children), the limit is not lowered, since it could not be raised again.
- **Lowering**: When the growth (2 seconds) exceeds 20 ms, or the growth over the last 4 samples exceeds 60 ms, the total limit is halved.
  - The floor is 1/8.
  - The interval between successive cuts is twice the usual round trip (100 to 1000 ms).
  - If the round trip still shows growth after the limit reaches the floor, traffic to spectators that have caught up is stopped as well (only keepalives (pings) remain).
  - If there has been no traffic to spectators that are catching up in the last second, traffic is stopped at once instead of halving the limit.
- **Restoring**: The limit is raised only after the growth is back to 10 ms or less.
  - Stopped traffic is restored after 1.5 seconds.
  - The lowered limit is raised by 1/8 per second, only while the growth over the last 4 samples is also 10 ms or less (back to full from the floor in 7 seconds).
  - While the samples are older than 1.5 seconds (menus, pause), the limit is neither lowered nor raised.

### 7-6. What happens on the spectator's side

- **Buffer**: A spectator starts using records once 3 frames of them have built up (so the match is shown about 50 ms behind the host). This delay applies only to spectators, never to the two players.
  A spectator keeps receiving records even while its local game is stopped (for example, while the window is being dragged). It holds up to about one hour of received records, and stops spectating if more than that builds up.
- **Catching up**: To a spectator who joins mid-match, the host sends everything from the start of the last match that went through the selection screens (or from the start of the current seg, if that is too far back).
  The spectator catches up as follows (`src/core/src/spectate_pace.rs`).
  - On the selection screens, it shortens the waits.
  - While more than 6 frames of match input are queued, it runs the game update several times per drawn frame to fast-forward. It returns to normal speed at 3 frames or fewer.
  - The fast-forward speed is decided from the number of queued frames and the average rate at which records arrive from the host.

  The upper limit of the speed is `[spectate] ff_fps`.
  This is a setting on the spectator's side. The range is 120 to 6000 fps and the default is 480 fps (8 times normal speed).
  The number of updates run per drawn frame is `ff_fps` ÷ 60, and any fraction is carried over to the next drawn frame.
  The following limits also apply.
  - The extra time used per drawn frame is at most 8 ms. On a slow PC, this limit takes effect first.
  - The spectator carries `ff_fps` ÷ 60, rounded up (at most 16), in JOIN as the number of updates. The host uses this number to decide the limit on traffic to that spectator (7-5). Settings above 960 fps are therefore capped by how fast records arrive from the host.
- **Input a spectator gives to the game**: A spectator applies the same mask as a match (`MATCH_SEND_MASK`; 2-4) to the input in the records (match, selection screens, screen changes) before giving it to the game (`src/dll/src/spectate_watch.rs`).
  Even if the host sets bits such as the screenshot key (P/Home) in the records, they have no effect on the spectator's PC.
  The input digest used for verification is also computed from the masked input.
- **Verification**: This checks whether the spectator's match is proceeding the same way as the host's.
  1. During a match, the host appends a verification record (`Record::Check`; type 9, 13 bytes) every 60 frames.
     It carries the frame number, the RNG state and draw count, both players' lives, and how the value was made (the game's values, or a digest of the input since the start of the seg).
  2. The spectator compares it with its own value for the same frame and counts mismatches in the log.

  If the spectator receives records directly from the host, it keeps spectating even after a mismatch.
  If it receives them from a relay, it sends BYE to the relay and goes back to the original host with the "direct only" mark (7-4).
  This is so that a relay that rewrites records can be noticed.
  It goes back only when the mismatched record came from that relay and the local pause has not gone out of step.

  Name, match status and verification records do not advance match time, so they are not counted in the number of queued records, fast-forward or speed adjustment.
- **Pause**: When a spectator presses Esc during a match, the local game's pause menu opens.
  - The pause menu reads only one input, with both sides combined. The spectator's local input is added to that one only, and the match input is left alone.
  - Records are not used on the frame where Esc is pressed or while the pause is open. The next record is used on the update 20 frames after the resume is chosen.
  - While the pause cannot be opened (during the replay of the host's pause, the end-of-match menu, and so on), records are not used and only drawing continues (shown as "Paused"; press Esc again to return).
  - If the open / close timing is off, the rest of that seg uses the drawing-only pause.
  - Records keep being received during the pause, so the host's resends do not increase.
- **Stopping**: Hold Esc for 3 seconds (inside or outside a match), or choose "Return to title" → "Yes" in the pause menu. When stopping inside a match, the tool keeps generating the spectator's input until the scene leaves the match, and returns the game to the title.


## 8. Replays

### 8-1. Automatic saving

After a match ends and input exchange has finished, the tool directly calls the game's own replay-saving function once.
It changes only the path it passes, so that the replay is saved to a dedicated folder.
The replay format, checksum and compression are produced by the game itself, so the file plays back like any other replay.

- **Location**: `<game folder>\Replay_HiganRTool\`. The layout is chosen with `[replay] layout` (`peer` = a "1P vs 2P" folder, `date`, `flat`, `pack50`).
- **File name**: `th9_udXXXX.rpy`, up to 9999 per folder.
- Before player names are used as folder names, `\ / : * ? " < > |`, control characters and characters missing from Shift-JIS are replaced, and reserved names (`CON`, `NUL` and so on) are avoided.
- Spectators also save the matches they watched to the end.
  The 1P and 2P names used for saving are fixed per seg, as the names at the time both were first present.
  A folder made while preparing a save and then not used is deleted if it is empty (`src/dll/src/replay_save.rs`).
  This keeps empty folders from piling up on the spectator's PC even if a modified host keeps changing the name records.

### 8-2. The `HGRT` mark

The `HGRT` mark identifies a replay as one played with HiganRTool.
The tool appends one USER chunk to the end of the replay and writes the match information in it (`src/core/src/replay.rs`).
USER chunks are outside the game's checksum, so the game reads a marked replay as usual.

**Kinds of mark**: There are two kinds, told apart by the version at the start of the body.

- **Version 1**: The mark of an automatic netplay save (8-1). It carries match information such as the opponent's name and the result.
- **Version 2**: The mark of a replay saved from the game's menu. It carries only the HiganRTool version and build number.

**How it is added (automatic save)**: The mark is added in this order.

1. At the hook site just after the replay file is closed (2-3), the tool learns that the save has finished.
2. Another thread appends one USER chunk to the end of the same file.

A file that already has an `HGRT` chunk is left alone.
A file whose USER chunks are malformed is not touched.

**Chunk layout**: `USER`, total length (u32), tag `HGRT`, body, NUL, in that order.

**Body layout**: Tab-separated ASCII, starting with `HIGANR` and the mark version. `key=value` pairs follow.
In values, every byte other than letters, digits and `-` `_` `.` `~` is percent-encoded (`%` plus 2 hex digits).
For example, the `:` in times becomes `%3A`.
Japanese text such as names is encoded byte by byte as UTF-8.
Readers skip keys they do not know.

The keys of version 1 are as follows.

| Key | Content |
|---|---|
| `peer` / `self` / `side` | Opponent's name, own name, own side (1 or 2) |
| `lat` / `ping` | Delay, RTT (ms) |
| `result` | `win` / `lose` / `draw` / `abort` |
| `at` | Local time of the PC that saved it (`YYYY-MM-DDThh:mm:ss`, no time zone). For example, `2026-09-25T23%3A05%3A09` is 23:05:09 on 25 September 2026 |
| `sync` | `rollback` or `delay` |
| `build` | HiganRTool build number |
| `start` | Match start time (UTC UNIX seconds) |
| `n` | Which match this is within the connection |
| `net` | RTT median and maximum, stall count, number of re-simulations, number of frames re-simulated |
| `r1`–`r16` | Per round: frames, winner, lives, C2 and C3 counts, boss attack counts, reversal counts, scores |
| `rx` | Number of rounds beyond the limit that could not be recorded |
| `charge` | The charge settings of 1P and 2P used in the match (`0` = slow / `1` = charge). The same values are written into the replay header |
| `role` / `p1` / `p2` | Only when saved by a spectator: `watch` and both names |

IP addresses, ports, connection codes, room names and connection IDs are never written (the keys come from a closed list).

**Mark for replays saved from the menu**: A replay saved from the game's menu (the Story, Extra and Match save) also gets a USER chunk of the same form after saving finishes (`src/dll/src/menu_save.rs`, `src/dll/src/menu_save_win.rs`, `src/core/src/replay.rs`).
This is so that replays from the normal modes can also be recognized as having been made with a game started through HiganRTool.

- **Body**: One tab-separated line: `HIGANR`, `2` (`MENU_MARK_VERSION`), `kind=menu`, `ver=` (HiganRTool's version name, up to 32 bytes) and `build=` (the build number), in that order.
  It carries no netplay information, so it has a different form from version 1.
  A reader that knows only version 1 can skip this mark. The same goes for a reader that does not know the `kind` value.
- **How it is added**: The two places in the game that call the replay-saving routine (the save screen, and the game's built-in netplay auto-save) are redirected, inside `DllMain`, to a function of the tool.
  That function calls the game's saving routine. After it returns, the function writes the path, start time and `game_mode` to atomic variables. It does not touch any file.
  Another thread picks them up and adds the chunk only if all of the following hold.
  - The path has one of the two expected forms (`replay/th9_NN.rpy`, `./replay/th9_udnNNN.rpy`).
  - The working folder is the game folder.
  - The file's modification time is at or after the start of this save.
  - The plaintext part of the replay can be read and it does not yet have an `HGRT` mark.
- **Writing to the game's files**: The only thing added is the USER chunk at the end of the one file that has just been saved.
  No other byte is changed.
  After adding it, the tool reads the file back and verifies that the earlier part is byte-for-byte the same, that the end equals the chunk added, and that the mark can be read.
- **Avoiding a crash when saving**: The game's saving routine has a bug that can crash the game when a long match is saved.
  The routine estimates the size of the buffer it allocates from 10 words on the stack (the per-stage flags).
  These 10 words are not initialized; they only hold values left by earlier calls.
  When saving Story, Extra or Match, if they are 0, stages are missed in the count and the estimate comes out too small. In a long match, the routine then writes past the buffer.

  HiganRTool avoids this as follows (`src/dll/src/replay_save_win.rs`).
  1. Just before calling the saving routine, it writes the real per-stage flags from the replay header to the position of those 10 words. It writes only in the area below esp on its own stack.
  2. It computes the estimate from the values after writing. If the estimate is smaller than the size needed, it does not call the saving routine.

  The automatic netplay save (8-1) also calls the saving routine through the same trampoline.


## 9. Automatic updates

In released builds, the loader checks for a new version before starting the game (`src/core/src/update.rs`, `src/loader/src/update.rs`).

1. It fetches the manifest from the room server's `/update/manifest`. The server returns the manifest exactly as it gets it from the distribution location (the latest GitHub Release), and caches it for 5 minutes. If it cannot get it within 1 second, it redirects with 302 instead.
2. It verifies the Ed25519 signature on the manifest's last line with the public key built into the exe. The signature covers the body with a fixed string (`"HiganRTool update manifest v1\n"`) in front, so signatures made for other purposes cannot be reused. The body is read only after the signature checks out.
3. If the version is newer, it asks in a window whether to update.
4. On "Yes", it downloads every file (the server's `/update/files/<name>` only redirects with 302 to the distribution location) and verifies that each size and SHA-256 matches the manifest.
5. It writes each downloaded file to `<name>.new`, reads it back and verifies it.
6. It replaces the files one by one: "current file → `.old`", then "`.new` → real name". If a step fails, it undoes the steps in reverse order. Its own exe is replaced last, and the new exe is started with the same arguments.

The details are as follows.

- The check times out after about 2 seconds in total. Even without network access, the game start is not delayed any longer than that. If the network fails, the game starts without the check, and no window is shown.
- The manifest is limited to 8 KiB and each file to 64 MiB.
- Only file names that follow these rules can be replaced. A name outside the rules is not used even if a signed manifest lists it.
  - Only ASCII letters, digits and `.` `_` `-`, up to 64 characters
  - Does not contain `..`
  - Is not a user's settings file (such as `HiganRTool.ini`), a log, `th09.exe` or a Windows reserved name
- `.old` files are deleted on the next start after the new version has successfully started the game.
- **When an update is cut short**: If a forced exit or a power failure stops the replacement partway, the next start restores the files. This keeps a mix such as an old exe with a new DLL from remaining.
  - While files are being replaced, a file named `update_replacing.new` is present. It holds the build number of the exe that started the replacement and the names of the files being replaced.
  - If this file exists on the next start, the loader restores the replaced files from `.old`. If the build number of the started exe is different, the replacement had finished through the exe, which is replaced last, so nothing is restored.
  - The next update is not checked for until the files have been restored. If another program is using a file and it cannot be restored, the loader tries again on every start until it can.
  - If it stopped while `HiganRTool.exe` was being replaced, `HiganRTool.exe` may be missing. In that case, remove `.old` from the name `HiganRTool.exe.old` and start it; the files are restored the same way.
- The check is skipped for your own builds (build number 0), for an exe placed inside the game folder, with `[loader] update_check = 0`, and in a few other cases.
- While you play, the DLL fetches the same manifest, verifies its signature and shows on screen if a newer version exists.
  It only shows the notice; files are replaced at the next start.
  - It fetches when the "妖怪 対 妖怪" menu opens and when a connection is made (if 10 minutes or more have passed since the last fetch), and when the end-of-match menu appears while connected (at most once every 30 minutes).
  - The request runs on its own thread, and the game thread does not wait for it.
  - It does not fetch for your own builds (build number 0) or with `update_check = 0`. It still shows the notice where the update before starting is not available, such as with an exe inside the game folder.
- The private key is not in this repository.


## 10. Logs and personal data

### 10-1. Logs

- Logs are written to `logs\` in the tool's folder, one file per day (`dll_YYYYMMDD.log`).
- Released builds delete logs older than 3 days on each start.
- The default (`[log] detail = 0`) is brief: start-up, connections, match milestones, errors and a final summary only.
- With `detail = 1`, the tool also writes detailed progress and per-frame CSV files (`_net_frames.csv.gz`, `_pacing.csv.gz`). Use it only when investigating a problem.

### 10-2. What is kept out of the logs

To keep personal data out of the logs, every line goes through a scrubbing step just before it is written (`src/core/src/log_scrub.rs`).
Being careful at each place that writes a log cannot catch things mixed into OS error messages and the like.
The following are replaced.

- The name of the Windows user folder → `<user>`
- Paths of the tool and game folders → fixed placeholders
- IP addresses → the kind of address (loopback, private, global) and the port
- Long strings shaped like connection codes → hidden

Player names, room names and seat tickets are never written to the logs in the first place.

### 10-3. What others can see

- **Opponent and spectators**: Your global IP address, player name and build identification.
- **Spectators among themselves**: In the spectator relay tree (7-4), a relay and its child spectators can see each other's global IP addresses. The relay can also see the child's spectator name.
- **Random match**: Strangers can see your IP address. Anyone can watch a match from the list when both players accept spectators, so the host's IP address is visible to unknown spectators too.
- **Room server**: Room names, connection codes (including the name, candidate addresses and the secret) and the connecting IP address. The server does not store them (6-6).


## 11. Security

This section sums up what HiganRTool protects, how it protects it, what it cannot protect, and how it is checked for vulnerabilities.
The details of each mechanism are in the other sections, which are referred to here.

### 11-1. What is protected

- **The PCs of the opponent and spectators**: Packets, connection codes and names that arrive from the opponent, spectators or a spectating host must not be able to run code on your PC or make it write files.
- **The match**: Third parties other than the opponent must not be able to read or modify the match input.
- **Connection secrets**: The secret in the connection code, and the content of match and spectator traffic.
- **Automatic updates**: Update files not signed by the developer, or versions older than the current one, must not be installed.

### 11-2. How it is protected

- **Encryption and authentication**: The tool does not implement its own cryptography; it uses crates.
  Key-exchange packets carry an HMAC tag made with a key derived from the secret, and every other packet is protected with ephemeral X25519 keys and ChaCha20-Poly1305 (4-3).
  The receiver verifies the tag or the encryption before reading the content, and drops packets that do not verify.
  There is no path that falls back to an unencrypted form.
  Reply codes are protected with a tag too (5-1).
- **Parsing bytes**: Every byte that arrives from the network is parsed in `src/core`, where `unsafe` is forbidden (1).
  Each type has a fixed length, and packets that do not match are dropped (4-1).
- **Input given to the game**: The opponent's input and the input in spectator records are masked before they are given to the game (2-4, and "Input a spectator gives to the game" in 7-6).
- **Where files are written**: Only fixed places in the game folder are written (2-5).
  A spectator's automatic save is written to a folder whose name has been sanitized, and folders that were not used are deleted (8-1).
- **Showing names**: So that the opponent's name cannot add lines or inject console control sequences, the following characters are replaced with `?` (`code_files::plain_line`; `src/core/src/code_files.rs`).
  - Control characters (Unicode category Cc)
  - Line separators (U+2028, U+2029)
  - Characters that change text direction (U+200E, U+200F, U+202A to U+202E, U+2066 to U+2069)

  They are replaced when a status line containing the opponent's name is written to the file passed between the DLL and the loader (`status.txt`), and when the loader shows it in its window.
- **Automatic updates**: The Ed25519 signature on the manifest is verified before it is read, and the file names that can be replaced are restricted by rules (9).
- **Room server**: The host's seat in a spectating room and posts to the spectator list are allowed only for connections holding a ticket carrying an HMAC under a key only the server holds (`SEAT_KEY`) ("Seat in the spectating room" in 7-2, and 6-5).
  Nobody else can enter a room in use (6-2).
- **Limits**: There are limits on how much traffic packets with a spoofed source can cause to be sent to third parties (reflection), and on the processing load on the receiver.
  - Before connecting: PROBE trains (4-2), answers to sources that are not candidates (5-4), LAN watch codes and how much is read per pass (5-6).
  - Spectating: the number of spectators ("Limit" in 7-1), traffic to slots without an ACK ("Cookie" in 7-3), the number of slots and their replacement ("Whether a slot is alive" in 7-3), resending and the number of introductions ("Introduction and admission" in 7-4), refusals when full ("Full host and returning spectators" in 7-4), and the amount of traffic to spectators (7-5).
  - Room server: connection counts (6-7), the number and lifetime of viewing connections (6-5), and the wait for replies in spectating rooms ("Seat in the spectating room" in 7-2).

### 11-3. What cannot be protected

The following either cannot be protected by design, or were accepted without adding mechanisms to protect them.
The tool is used in a small community, so preventing harm to the PCs of the opponent and spectators and to the match comes before stacking up mechanisms against harassment.

- **IP addresses**: Players connect directly, so your opponent and spectators learn your IP address ("What this does not protect against" in 4-3, and 10-3).
- **People who have seen a connection code**: "What this does not protect against" in 4-3.
- **LAN**: "What this does not protect against" in 5-6.
- **Anyone who knows the room name**: Anyone who knows a room name can see its room-name list (6-3) and create a waiting entry.
  Names are self-declared, so the name on a waiting row may not be that person.
  A list holds up to 20 entries, so someone creating waiting rows from many IPs can fill it (up to 2 per IP). In that case, use another room name.
  In the rooms that clients of v1.2.1 or earlier enter directly with the typed name (6-2), a room name in use still belongs to whoever used it first.
- **The seat in a spectating room**: "What this does not protect against" under "Seat in the spectating room" in 7-2 (someone who makes a match in the same room later, and the opponent also holding a ticket).
  In addition, if the connection to the server's room drops during a match, the room becomes free (6-2).
  Someone who knows the name of that room (for a room match, someone who saw the waiting row in the list before the match was made) can then make their own match in that room, get a newer ticket, and take the seat in the spectating room.
  Spectators who come after that receive that person's spectating code. So they receive fake match records from that person, and that person learns their IP addresses.
  Even then, the protections on the spectator's side, such as the input mask (7-6), still work, so the effect on the spectators' PCs stays within what they allow.
- **The spectator's seat in a spectating room**: Only one spectator at a time can wait for the spectating code in a spectating room (`w.`).
  If the same person keeps taking that seat again every 10 seconds, it becomes hard for new spectators to get in.
  People already spectating are not affected.
- **Sides in character select**: The opponent can forge the 1P/2P side written in the character-select confirm and cancel packets (STEP_REQ, STEP).
  So an opponent using a modified tool can confirm or cancel your character.
  The effect stays within choices that are visible on screen and can be made again, and does not reach the PC's memory or files.
- **Filling the spectator list**: Someone can fill the spectator list with tickets obtained by making matches with their own two connections (6-5).
  The limit of 2 entries per IP address (per /64 for IPv6) still applies.
- **The server's free tier**: Rooms in use, and posts to the room-name list and the spectator list, have no maximum lifetime as long as keepalives (pings) keep coming.
  So someone can keep their own matches going, keep the server's alarms running, and use up the server's free tier.
  Judging from the usage so far, this is unlikely to reach the limit.
- **The match path**: Someone who can eavesdrop on the traffic can point the match path at another address and stop the match in any of the following cases (cases that "Candidates come first" in 5-4 does not prevent).
  - None of the peer's packets arrive from a candidate in the connection code (because the peer's router rewrites the port), and a captured and resent reply arrives first.
  - The peer is at a candidate, but none of its HELLO, HELLO_ACK and AGREE arrive from a candidate before the connection is made, and the connection is made with a resent packet.
  - Someone who can spoof source addresses resends a reply with a forged address of a code candidate, and makes the tool switch to an unusable candidate of a peer whose router rewrites the port (an estimate).

  In every case only the match or the connection stops, and the content of the match stays protected by encryption.
  Preventing these would need a way to move the path after the connection is made, which the tool does not have.

### 11-4. Vulnerability checks

The source of v1.2.1 was checked with audit tools in which AI agents read the source.

- **Cloudflare's `security-audit`** (MIT; https://github.com/cloudflare/security-audit-skill ): run 3 times.
  The first run covered automatic updates, the P2P traffic of matches and spectating, the use of cryptography, and the room server.
  The second and third runs covered the code changed since the previous run, and the source after the previous run's needs-validation findings were fixed.
- **Trail of Bits' `rust-review`** (CC-BY-SA-4.0; https://github.com/trailofbits/skills ): run once.
  It covered `src/core` and `src/dll`, looking at `unsafe`, FFI, concurrency and panics.

The results were as follows.

- **Confirmed** (findings verified by running the code): 0.
- **Needs validation** (findings built up by reading the source): 28 in total over the 3 runs of `security-audit` (6 in the first, 14 in the second, 8 in the third).
  The main fixes were for things that harm a PC (a spectating host making a spectator's PC create screenshots or empty folders) and for amplified reflection to third parties (PROBE trains, spectator JOINs, LAN watch codes).
  How seats and slots are taken, reuse of HELLO, limits on counts and other points were fixed as well.
  The remaining findings about harassment and the free tier were accepted as items that cannot be protected in 11-3.
- **`rust-review`**: 2 findings, both missing settings (no `rust-version` in the workspace, and no lint that mechanically stops `unsafe` without `// SAFETY:`).
  Both were fixed, and the missing `// SAFETY:` comments were filled in.
  There were 0 findings about the code itself.

The limits of these checks are as follows.

- Neither tool ran the target code.
  Where there were no findings, it means only that nothing was found, not that the absence of vulnerabilities was verified.
- The third run stopped after a single pass of searching for findings.
- The tools themselves are not included in this repository or in the released files.

Known vulnerabilities in dependencies are checked with Dependabot (12).


## 12. Building and testing

```
rustup target add i686-pc-windows-msvc
cargo build --release
```

This produces `higanrtool_loader.exe` and `higanrtool.dll` in `target\i686-pc-windows-msvc\release\`.
Rename them to `HiganRTool.exe` and `HiganRTool.dll` and put them in the same folder.
Visual Studio Build Tools is used as the linker.
The target and the static CRT are set in `.cargo/config.toml`.

- Released zips are built by a separate procedure that embeds the build number and enables the `dist` feature. The `dist` feature changes the following.
  - Automatic updates work.
  - The build contains the content of the shipped `HiganRTool.ini`.
  - Strings used only in development logs (references to the research notes for each hook site) are left out.
- Your own builds get build number 0 and cannot connect to the released zip. Number-0 builds can connect to each other.
- If you distribute a modified build, build it with your own number (below 2^24) in the `HIGANR_BUILD_NUMBER` environment variable.
  Then only people using the same files connect to each other (4-4).
  Presenting the build identification of an official release is prohibited by the additional terms in `LICENSE`.
- This repository runs tests with GitHub Actions on every push and pull request (`.github/workflows/tests.yml`).
  They are the Rust tests (`cargo test --workspace`), the release build, and the server tests (vitest).
  Locally, run `cargo test --workspace`, and `npm ci` and `npm test` in `src/server`, to run the same set.
- Dependabot checks for updates of dependencies (Rust crates, the npm packages in `src/server` and GitHub Actions) weekly and opens pull requests.
  They are taken in after the tests are confirmed to pass.
- The following run only in the development environment. The data they use is not in this repository, so these tests are not built here.
  - Verification on the actual game
  - Tests that check its preparation (test settings and procedures)
- Real-time tests (`#[ignore]`) can be run locally with `cargo test --workspace -- --ignored`.


## 13. Prior work

All code was written from scratch.
The following were used only as references for how things work (no code was copied):

- **adonis**: The existing netplay tool for this game. Where to take input, the idea of input delay, and how automatic saving behaves. There is no compatibility with it.
- **Ju.N.Owen**: The netplay tool for Touhou 19. How rooms and connection codes are used, and the in-game menu.
- **thprac**: Starting the game suspended and loading a DLL into it, and adding a mark to a replay's USER chunk.
- **giuroll**: The idea of tracking allocations so that rollback can undo them.
- **vpatch**: The job of frame pacing.
- **Hooking libraries such as MinHook**: Suspending all threads and checking EIP before writing.

The crates used and their licenses are listed in `THIRD_PARTY_LICENSES.txt` in the released zip.
For cryptography it uses RustCrypto (`hmac`, `sha2`, `hkdf`, `chacha20poly1305`), `x25519-dalek` and `ed25519-dalek`.
