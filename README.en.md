# HiganRTool

<!-- zip:skip -->
[![tests](https://github.com/Mako-th/HiganRTool/actions/workflows/tests.yml/badge.svg?branch=main)](https://github.com/Mako-th/HiganRTool/actions/workflows/tests.yml)

[日本語](./README.md)
<!-- /zip:skip -->

<!-- zip:only
Screenshots are in the README on GitHub.
https://github.com/Mako-th/HiganRTool
-->

An **unofficial** online battle tool for Touhou Kaeizuka ~ Phantasmagoria of Flower View (Touhou 9, ver.1.50a).
It borrows the unused "妖怪 対 妖怪" entry in Match Mode and adds online battles and spectating to the in-game menu.
Its rollback netcode predicts the opponent's input and keeps the game going, so you can play comfortably with less delay.

**It is not affiliated with ZUN or Team Shanghai Alice.
Use at your own risk.**

<!-- zip:skip -->
<img src="images/menu_en.png" width="400" alt="The online menu"> <img src="images/match.png" width="400" alt="A match in progress">
<!-- /zip:skip -->


## Overview

### Main features

**Playing**

- **Random match**: Play someone who chose Random match at the same time.
- **Room match**: Two players enter the same room name to play each other.
- **Connection codes**: Play without the server by sending connection codes to each other over Discord or similar.
- **LAN**: Play someone on the same LAN.
  It also works over the virtual LANs of Radmin VPN, Hamachi and ZeroTier.
- **Rollback netcode**: It rarely stops even on an unstable connection, and keeps the input delay low.
  You can also switch to the delay netcode, which waits for the opponent's input.
- **Almost no port forwarding**: You can usually connect without changing your router settings.

**Spectating**

- **Spectating**: Up to 10 people can watch a match in progress.
  If you join mid-match, you catch up in fast-forward.

**Other**

- **Automatic replays**: A replay is saved automatically for every match.
- **Fast and slow replay playback**: While a replay plays, holding Skip (Ctrl) plays it fast and holding Slow (Shift) plays it slow.
- **Two keyboards in 人間 対 人間**: Play on one PC with a separate keyboard for 1P and 2P.
- **日本語 / English**: You can switch the language of the tool's screens.
- **Automatic updates**: The tool checks for a new version every time it starts, and can update itself.

### Requirements

- Windows (tested on Windows 11)
- Touhou Kaeizuka (ver.1.50a)
- A way to talk to your opponent (Discord, etc.; not needed if you only play random matches)


## Getting started

If this is your first time, follow these steps in order.
The details are in "Features in detail" and "Settings".

### 1. Install and start

1. Open the [Releases page on GitHub](https://github.com/Mako-th/HiganRTool/releases) and download **HiganRTool-vX.X.X.zip** from "Assets" of the version at the top (X.X.X is the version number).
2. Right-click the downloaded zip and choose "Extract All".
3. Move the `HiganRTool` folder inside the extracted folder to a place **outside** the game folder (e.g. `C:\Games\HiganRTool\`).
   If you put it inside the game folder, online play and updates do not work and logs are not saved.
4. Run `HiganRTool.exe` in that folder.
5. The first time only, a window asks for the game folder. Choose the folder that has `th09.exe`.
6. The game starts.

Do not put the `HiganRTool` folder under Program Files either.
Updates and logs cannot be saved there.

If "Windows protected your PC" appears, click "More info", then "Run anyway".
The tool works by loading its main file (a DLL) into the game, so antivirus software may also show a warning (→ see "What the tool does to the game").
If a firewall prompt about `th09.exe` appears, check "Private networks" and click "Allow access".

### 2. Set your player name

1. From the title, go to "Match Mode" → "妖怪 対 妖怪" to open the online menu.
2. Choose "Settings".
3. Choose "Player name", type your name and press Enter (letters, digits and symbols, up to 32 characters; Japanese cannot be used).
4. Choose "Back" to return to the menu.

Your name is shown to your opponent and spectators.

<!-- zip:skip -->
<img src="images/settings_en.png" width="400" alt="The settings screen">
<!-- /zip:skip -->

### 3. Connect to your opponent

Choose the way that suits your opponent.

| Opponent | Use |
|---|---|
| Anyone | Random match |
| Someone you have arranged to play | Room match |
| Someone on the same LAN | LAN (→ see "LAN") |

Random match and Room match find your opponent through a server run by the developer (the room server).
If you cannot reach the server, use connection codes (→ see "Connection codes").
**Use the same version of HiganRTool as your opponent.
Different versions cannot connect to each other.**

**Random match**

1. Choose "Random match" under Play.
2. Wait until an opponent is found.

**Room match**

1. Agree on a room name with your opponent (letters, digits and symbols, e.g. `my-room`).
2. Both players enter the same name in "Room name" in the menu.
3. The first player chooses "Room match" under Play and waits.
4. Once the first player is waiting, the second player also chooses "Room match" and picks the first player's row in the list.

Two waiting players are not connected to each other.
If you chose it at the same time and both of you are waiting, one of you should choose "Stop waiting" and redo step 4.

In both random match and room match, a sound plays when you are connected.
While waiting, you can close the menu and play other modes.

### 4. Play

1. When connected, choose "妖怪 対 妖怪" in Match Mode.
   If you waited with the menu open, the menu closes and it is chosen for you.
   Just wait in that case.
2. When both players have chosen it, the game goes to difficulty select.
3. Choose the difficulty, characters and map, and the match starts.
   Either player can choose the difficulty and the map.

During a match, the connection status is shown at the bottom left.

<!-- zip:skip -->
<img src="images/match_guide.png" width="640" alt="What the match screen shows">
<!-- /zip:skip -->

1. **Player names**: 1P (red) on the left, 2P (blue) on the right.
2. **Delay**: The number of frames your input is delayed.
3. **Ping**: The round-trip time to your opponent (smaller means less lag).
4. **Rollback**: The number of frames that were rolled back and run again when the opponent's input arrived.
   It shows the largest value in the last second.
   It appears only with the rollback netcode.

By default, the delay is set automatically.
To change it by hand, press Ctrl+0 to 8 (→ see "Delay").
Ctrl+9 sets it back to automatic.

### 5. Finish

When a match ends, a menu appears and each player chooses an item.
The two of you can choose different items. The lower one in the menu takes priority.
While the other player has not decided yet, you can take back your decision with Cancel.

- **Rematch**: Play again with the same characters.
- **Change character**: Go back to character select.
- **Save replay and quit**: Disconnect without waiting for the opponent's decision.
  The game's replay save screen is skipped.

The replay is saved automatically whichever you choose.
It is saved in `Replay_HiganRTool` in the game folder (→ see "Replays").

### 6. The next time you play

Just run `HiganRTool.exe` and the game starts.
If you start the game from `th09.exe` or another launcher, this tool is not loaded.

If there is a new version, the tool asks "Update now?".
Choose "Yes" to update automatically (→ see "Updates").


## Features in detail

### Menu

Go to "Match Mode" → "妖怪 対 妖怪" from the title to open it.
Select with ↑↓, and use Confirm and Cancel.
A gamepad works too.

<!-- zip:skip -->
<img src="images/menu_guide_en.png" width="640" alt="What the menu shows">
<!-- /zip:skip -->

1. **Play**: Play a random match or a room match.
2. **Watch**: Watch random matches and room matches.
3. **Connect code**: Connect with connection codes, without the server.
   Watch codes are entered here too.
4. **LAN**: Play and watch inside the same LAN.
5. **Settings**: Set your player name, side, netcode, delay and language (→ see "Settings in the menu").

- While waiting, the waiting time is shown to the right of the row you chose.
- To stop waiting, choose "Stop waiting" at the bottom of the menu.
- "Back" closes the menu.
  You keep waiting even after the menu is closed.

### Random match

Play someone who chose Random match at the same time, without deciding on a room name.
While waiting, "Random match waiting" is shown at the top left.

- **Your global IP address is visible to opponents you do not know.**
  If that worries you, use a room match or connection codes.
- The match appears in the watch list, and anyone can watch it.
  If you do not want to be watched, refuse spectators in the settings (→ see "Commonly changed settings").

### Room match

Two players who entered the same room name play each other.
When you choose "Room match", a list shows the players waiting and the matches in progress under that room name.

<!-- zip:skip -->
<img src="images/room_list_en.png" width="400" alt="The room match list">
<!-- /zip:skip -->

- **A waiting player's row**: Choose it to connect to that player.
- **A match in progress**: Choose it to watch.
- **Host a match**: You start waiting.

If nobody is there, you start waiting without seeing the list.
While waiting, "Room ... waiting" is shown at the top left.
Two waiting players are not connected to each other.
If both of you are waiting, one of you should choose "Stop waiting", choose "Room match" again and pick the other player in the list.

**Rules for room names**

- You can use letters, digits and symbols, up to 32 characters.
  Spaces at the start and end are removed.
- `` ` ``, `;` and `/` cannot be used.
- Names starting with "w.", "q." or "r." cannot be used.
- Choose a name that others are unlikely to use.
  If someone else uses the same name, people you do not know may connect to you or watch your match.

### Connection codes

This connects you without the server.
Use it when the room server does not respond, for example.

1. One player chooses "Create play code".
   The code is copied to the clipboard, so send it to your opponent.
2. The other player copies the code they received, then chooses "Paste play code".
   A reply code is copied to the clipboard, so send it back.
3. The first player copies the reply code, then chooses "Paste reply code".

Codes expire after 30 minutes.
A code contains your global IP address, so send it only to someone you trust.

### LAN

Play someone on the same LAN without the server.
It also works at an offline venue, or between two PCs joined by a LAN cable.

**Host (the player who waits)**

1. Choose "Host" under LAN in the menu.
2. Your addresses appear below the menu. Tell one to your opponent (if there are 4 or more, scroll with ↑↓ to see the rest).

**Client (the player who joins)**

1. Choose "Client" under LAN in the menu.
2. Enter the host's address (e.g. `192.168.0.2:17723`).
   You can leave out `:17723`.

The address you entered last time is remembered.
Only the first player to join a host becomes the opponent.
With different hosts, any number of pairs can play on the same LAN at the same time (not tested in a real environment).

#### Using a virtual LAN (VPN)

You can also play someone far away over LAN if both of you join the same network in Radmin VPN, Hamachi or ZeroTier.
On the host's screen, the address carries the name of the VPN, as in "26.12.34.56:17723 (Radmin)".
Tell your opponent the address of the VPN you both use.
When the VPN tool connects through a relay, the lag increases by that much.

#### When you cannot connect over LAN

- When there is no router in between, or over a VPN, Windows may treat the network as a public network.
  Allowing only "Private networks" then keeps your opponent's packets from arriving, so also allow "Public networks" in the firewall prompt.
- When two PCs are joined directly by a LAN cable, a `169.254.x.x` address should appear on the host's screen (not tested in a real environment).

### From connecting to the match

- After connecting, the game goes to difficulty select when both players choose "妖怪 対 妖怪" in Match Mode.
  If you had the menu open when you were connected, it is chosen for you.
  If you were playing another mode, stop at a good point and choose "妖怪 対 妖怪".
- "Side" in "Settings" decides who is 1P.
- To disconnect, press Cancel on the Match Mode or difficulty screen and choose "Yes".
- When the match is over and the connection closes, you return to "妖怪 対 妖怪".
  Choose it again to open the menu.

If the opponent stops responding for about 2 seconds, "Waiting for the opponent..." appears at the top left.
Hold Esc for 3 seconds while it is shown to disconnect.
If there is no response for 60 seconds, the tool disconnects by itself.

### Controls during a match

| Key | Action |
|---|---|
| Ctrl+0 to 8 | Set the delay to that value |
| Ctrl+9 | Set the delay to automatic |
| Ctrl+Tab | Change the netcode (character select screen only) |
| Ctrl+C | Copy the watch code (host only) |
| Ctrl, or skip on a gamepad | Pick a character or map at random, skip the dialogue after a match |
| P / Home | Take a screenshot (saved in the game's `snapshot` folder) |

Changing the delay or the netcode, choosing the difficulty and map, and skipping apply to both players whichever of you presses the key.
Ctrl+number and Ctrl+Tab also count as pressing Ctrl, so be careful: they can trigger a random pick or a skip.
The host is the player whose top-left message said "(host)" when you were connected.

On the character select screen, the netcode is also shown at the bottom left.
The brackets to the right of Delay show "(A)" when it is automatic, and the value recommended from ping when it is set by hand.

### End-of-match menu

Each player chooses an item.
The item 1P is on is outlined in red, and the item 2P is on in blue.

<!-- zip:skip -->
<img src="images/end_menu.png" width="400" alt="The end-of-match menu"> <img src="images/end_menu_zoom.png" width="400" alt="Close-up of the menu with 1P on Rematch and 2P on Change character">
<!-- /zip:skip -->

- The game moves on when both players have decided.
  If you chose different items, the lower one in the menu takes priority (with "Rematch" and "Change character", the game goes to "Change character").
- Until both players have decided, you can take back your decision with Cancel.
- If either player decides on "Save replay and quit", the connection closes without waiting for the other player.
- If the replay of the match was saved automatically, the game's replay save screen does not appear.
- If a new version is released while you are playing, it is shown at the top left of the menu.

### Spectating

| Match you want to watch | Steps |
|---|---|
| Random match | Choose "Random match" under Watch, then choose a match in the list |
| Room match | Ask for the room name and enter it in "Room name", choose "Room match" under Watch, then choose a match in the list |
| A match connected with codes | Use a watch code (→ see "Using a watch code") |
| LAN match | After the two players have connected, choose "Watch" under LAN and enter the host's address |

The list shows "1P name vs 2P name   spectators/limit".
Full matches are greyed out.
Anyone who knows the room name can watch a room match.

**Using a watch code**

1. Once the two players have connected, the host presses Ctrl+C.
   The watch code is copied to the clipboard, so send it to the spectator.
2. The spectator copies the code they received, then chooses "Paste watch code" under Connect code.

With a watch code, the spectator's packets must be able to reach the host directly.
If you cannot watch, join the same LAN, or check that UPnP works on the host's router.
If UPnP is not available, the host has to open a port by hand (→ see "Opening a port").

**While watching**

- If you join mid-match, you catch up from the start of the match in fast-forward.
- Press Esc to open the pause menu.
- To stop watching, hold Esc for 3 seconds.
  "Return to title" in the pause menu also works.
- If you watch a match to the end, the replay is saved on your side too.

**Relaying between spectators**

In random matches and room matches, spectators relay the match to other spectators so that the two players' connections are not burdened.
The spectator who relays and the spectator who receives the relay can see each other's global IP addresses.
If you do not want to relay, turn it off in the settings (→ see "Commonly changed settings").

### Replays

One replay is saved each time a match ends.
It is saved in `Replay_HiganRTool\<1P> vs <2P>\` in the game folder.
The match information is stored inside the file, so it is not lost when you move the file.

**Watching in the game**

Copy the file you want to watch into the game's `replay` folder.
During playback, hold Skip (Ctrl) for fast playback and Slow (Shift) for slow playback.
You can change the speeds in the settings (→ see "[pacing] Frame timing").

**If you cannot find the replays**

If the game is under Program Files, Windows saves them to the folder of the same name under `%LOCALAPPDATA%\VirtualStore\` (the game's own `replay` folder works the same way).
Type `%LOCALAPPDATA%\VirtualStore` into the Explorer address bar to open it.
If you start the tool as administrator, they are saved directly in the game folder.

**Details**

- You can change the file names and how folders are split (→ see "[replay] Saving replays").
- When a folder is full up to `th9_ud9999`, saving continues in a folder with `_2`, `_3` and so on added to the name.
- The game has a bug that crashes it when saving the replay of a long match, but it does not crash while you use this tool.
- If you play back a Story or Extra replay that reached stage 9 with Lyrica in her 2P color without HiganRTool, the game crashes.
- In fullscreen with vsync on, it can take up to about 0.1 seconds for fast playback to start the first time you press Skip.

### Two keyboards in 人間 対 人間

You can play on one PC with a separate keyboard for 1P and 2P.

1. After the game starts, press any key on each of the two keyboards.
   The prompt does not appear unless both have been pressed.
2. Choose "人間 対 人間" in Match Mode, and a prompt appears at the top left.
3. Following the prompt, 1P and 2P each press Z, X, Shift, ↑, ↓, ← and → in order on their own keyboard.

- Press a gamepad button or Esc while the prompt is shown to play without splitting that time.
- If one person uses two devices (such as a keyboard and a separate numpad), press the keys for the prompt across both of them.
  Every keyboard you press belongs to that player, so one player can use more than one.
- While the keyboards are split, input from anything other than the assigned keyboards (including gamepads) does not work.
- The assignment stays for rematches and character changes.
  It ends when you return to the title or Match Mode, or move on to the replay save screen.

### Updates

The tool checks for a new version every time it starts (at most about 2 seconds; if there is no internet connection, it just starts).
If there is a new version, it asks "Update now?".

- **Yes**: It replaces the files and starts again with the new version.
  The changes are shown. Press Enter when you have read them, and the game starts.
- **No**: It starts with the current version.

`HiganRTool.ini` is rewritten to match the new layout.
Settings you changed are kept, but comments you added are not.
If replacing or restarting fails, the tool goes back to the old version automatically.

**Going back to the previous version**

Right after an update, you can go back by hand.

1. Close the game and `HiganRTool.exe`.
2. Rename `HiganRTool.exe` and `HiganRTool.dll` to other names.
3. Remove `.old` from the names `HiganRTool.exe.old` and `HiganRTool.dll.old`.

The `.old` files are deleted at the next start after the new version has started the game once.


## Settings

You can change settings in "Settings" in the menu and in `HiganRTool.ini`.
Settings changed in the menu are also written to `HiganRTool.ini`, so both always have the same value.

### Settings in the menu

- **Player name**: The name shown to your opponent and spectators.
- **Side**: Any (default) / 1P / 2P.
  If only one player chose Any, the other player's choice is used.
  If both want the same side, or both chose Any, it is random.
- **Netcode**: rollback (default) / delay.
  If either player has rollback, rollback is used (→ see "Netcode").
  To play with delay, both players should set delay.
- **Delay**: auto (default) / 0F to 8F.
  auto picks the value from ping (→ see "Delay").
- **Language**: 日本語 / English.
  At first it follows the Windows display language.
  Logs are always in Japanese.

While entering a room name, player name or LAN address, you can paste with Ctrl+V and copy with Ctrl+C.
Pasting replaces what is in the field.

### Commonly changed settings

For settings not in the menu, open `HiganRTool.ini` in Notepad or another editor.

| What you want to do | Category | What to write |
|---|---|---|
| Refuse spectators | [spectate] | `enable = 0` |
| Do not relay while watching | [spectate] | `relay = 0` |
| Change the window size | [window] | `width = 1280` and `height = 960` |
| Turn on vsync (fullscreen only) | [pacing] | `vsync = on` |
| Speed of fast replay playback | [pacing] | `replay_skip_fps = 600` |
| Make the notification sounds quieter | [ui] | `chime_volume = 50` |
| Turn off automatic updates | [loader] | `update_check = 0` |
| Choose the game folder again | [loader] | Leave nothing after `game =` |

- **Refuse spectators**: If either player has `0`, the match cannot be watched.
  It is not listed under Random match either.
- **Do not relay while watching**: You no longer relay to others, but you may still receive the match from someone who relays it.

### How to edit `HiganRTool.ini`

To make the window 1280x960, find these lines in the file and delete the `;` at the start of each line.

```
[window]
width = 1280
height = 960
```

- A line like `[window]` is a category, and the lines below it, such as `width = 1280`, are the settings of that category.
  Always write a setting under its own category.
- Lines starting with `;` or `#` are not used.
  You can write a comment at the end of a line after a space and a `;`.
- After editing, save the file, close the game and start it again from `HiganRTool.exe`.
- A line that cannot be read is skipped on its own, and the default is used.
  The lines that could not be read are shown below the menu.
- If you write characters other than Japanese (such as Chinese), save the file in UTF-8.
  They are not read correctly in other encodings.

### All settings

#### [netplay] Network and matches

| Key | Meaning |
|---|---|
| name | Player name |
| room | Room name |
| lan_host | The host address last entered under LAN |
| host_seat | Side `1` / `2` (Any if there is no line) |
| mode | Netcode `rollback` (default) / `delay` |
| delay | Delay `auto` (default) / `0` to `8` |
| rollback_hit_se | Hit sound with rollback `confirmed` (default; plays once the opponent's input has arrived and the hit is confirmed, up to about 130 ms late) / `live` (plays when predicted; if the prediction is wrong, it can play without a hit) |
| rollback_cutin_se | Cut-in sound with rollback `confirmed` (default; plays once the opponent's input has arrived and the cut-in is confirmed, up to about 130 ms late) / `live` (plays when predicted; if the prediction is wrong, it can play without a cut-in) |
| bind | UDP port to listen on `auto:17723` (default). You can change the number to a port you can forward. It does not need to match your opponent's |
| upnp | Open the listening port with UPnP `on` (default) / `off` |
| ipv6 | Use IPv6 `on` (default) / `off` |
| stun / stun2 | Servers asked for your global IP address. Nothing is asked if left empty |
| enable / scope / code_side / room_server / check | Basic network settings. Do not change them, as you may become unable to connect |

#### [pacing] Frame timing

| Key | Meaning |
|---|---|
| mode | How frames advance `auto` (default; the tool keeps 60.000 fps, but leaves it to the game in fullscreen with vsync) / `game` (leaves it to the game; fast and slow replay playback do not work) |
| wait | How to wait while keeping 60.000 fps `passive` (default; light processing load) / `active` (slightly less delay, heavy processing load) |
| vsync | Vsync `off` (default) / `on` / `game` (follows the custom.exe setting). Only fullscreen changes |
| replay_skip_fps | Fast replay playback in fps `1` to `6000` (default `240`). It may not reach that speed depending on your PC |
| replay_slow_fps | Slow replay playback in fps `1` to `1000` (default `30`) |

#### [replay] Saving replays

| Key | Meaning |
|---|---|
| enable | Automatic saving `1` (default; save) / `0` (do not save) |
| layout | How folders are split `peer` (default; `<1P> vs <2P>`) / `date` (by date) / `flat` (not split) / `pack50` (50 per folder, with names you can copy straight into the game's `replay` folder) |
| name | File name (default `th9_ud{num}`). You can use the symbols below |

The following symbols in `name` are replaced when the replay is saved.
Other characters are used as written.

| Symbol | Replaced with | Example |
|---|---|---|
| `{num}` | Number (4 digits) | `0001` |
| `{date}` / `{time}` | Date (yyyymmdd) / time (hhmm) | `20261028` / `2313` |
| `{1Pchara}` / `{2Pchara}` | Character | `Reimu` |
| `{1Pname}` / `{2Pname}` | Player name | `Alice` |
| `{side}` | Your side | `1P` |
| `{result}` | Your result | `win`, `lose` or `draw` |
| `{winner}` | The side that won (`none` when undecided) | `1P` |
| `{round}` | Number of rounds | `3` |
| `{wins}` | Rounds won | `2vs1` |
| `{length}` / `{rlengths}` | Length of the match / of each round | `3m42s` / `1m05s-1m22s` |
| `{rlifes}` | Life left at the end of each round | `10vs0-0vs3` |
| `{sync}` / `{delay}` / `{ping}` | Netcode / delay / ping | `rollback` / `2F` / `33ms` |

Example: `th9_ud{date}-{time}_{1Pchara}VS{2Pchara}_{round}R_{winner}win`

- Characters that cannot be used in a file name (`\ / : * ? " < >`, the vertical bar and control characters) become `-`.
- A name that is too long is cut from the end (about 80 characters as a guide).
  If the folder path is so long that not even 8 characters are left, the replay is saved as `th9_udXXXX.rpy`.

#### [spectate] Spectating

| Key | Meaning |
|---|---|
| enable | Spectating `1` (default; allowed) / `0` (not allowed; if either player has `0`, the match cannot be watched) |
| relay | Relaying while watching `1` (default; relay to other spectators) / `0` (do not relay) |
| ff_fps | Fast-forward fps when you join mid-match `120` to `6000` (default `480`). It may not reach that speed depending on the connection |

#### [window] Window

These have no effect in fullscreen.
If they are not written, the window opens at its usual size.

| Key | Meaning |
|---|---|
| width / height | Size of the window's contents in pixels |
| x / y | Position of the window's top-left corner (write both) |
| titlebar | Frame and title bar `1` (show) / `0` (hide) |
| alwaysontop | Always on top `1` (on) / `0` (off) |

#### Others

| Category | Key | Meaning |
|---|---|---|
| [pad] | pov | Make the D-pad work on gamepads of a type the game does not recognize `1` (default; on) / `0` (off) / `always` (for diagnosis) |
| [input] | split_keyboards | Split two keyboards between 1P and 2P `1` (default; on) / `0` (off) |
| [bugs] | lyrica_2p_color | Fix the bug where the game closes when you reach stage 9 of Story or Extra with Lyrica in her 2P color `1` (default; fix) / `0` (do not fix) |
| [ui] | lang | Language of the tool's screens `auto` (default; the Windows display language) / `ja` / `en` |
| | status_side | Where the connection status is shown during a match `1p` (default; bottom left) / `2p` (bottom right) / `self` (your side) / `opponent` (the opponent's side). It is always at the bottom left while watching |
| | chime_volume | Volume of the notification sounds `0` to `100` (default `100`) |
| [log] | detail | Amount of logging `0` (default; brief) / `1` (detailed; for bug reports) |
| [loader] | game | Location of the game's `th09.exe` |
| | update_check | Check for new versions `1` (default; on) / `0` (off) |


## What is in the folder

| File | What it is |
|---|---|
| HiganRTool.exe | Start from here |
| HiganRTool.dll | The main part, which runs inside the game |
| HiganRTool.ini | Settings (→ see "Settings") |
| HiganRTool_replay_fix.exe | The Replay Repair Tool (→ see "Replay Repair Tool") |
| README.txt / README_en.txt / LICENSE.txt / THIRD_PARTY_LICENSES.txt | This manual (Japanese / English) and licenses |
| logs | The log folder (created when you start the tool) |


## Troubleshooting

### The game or the menu does not start

| What happened | What to do |
|---|---|
| A black window showed a reason and stopped | Tell the developer the message |
| "This folder is not writable, so updates and logs cannot be saved." | Move the `HiganRTool` folder to a place you can write to, such as Documents |
| "th09.exe is set to run as administrator." | Run `HiganRTool.exe` as administrator too |
| The game starts, but the menu does not open from "妖怪 対 妖怪" | Start it from `HiganRTool.exe`, not from `th09.exe` or another tool |
| `HiganRTool.exe` is missing (for example, after a power failure during an update) | Remove `.old` from the name `HiganRTool.exe.old` and start it |
| A setting has no effect | Check whether a line that could not be read is shown below the menu (→ see "How to edit `HiganRTool.ini`") |

### Problems when playing or watching

| What happened | What to do |
|---|---|
| "HiganRTool version differs from the opponent" | Both players should update to the latest version |
| "The server is not responding." | Use connection codes (→ see "Connection codes") |
| "The host did not answer." (LAN) | Check that the host is waiting and that the address is right. If both are, allow `th09.exe` in the firewall |
| "The host already has an opponent." (LAN) | Ask the host to start waiting again |
| "This match cannot be watched" | One of the two players refuses spectators |
| "Desync detected. This match was stopped." | Press Esc to go back to the menu. Both players, please send the `logs` folder to the developer (→ see "Reporting bugs") |
| A warning with a number appears at the top left and you cannot connect | Follow the steps for that number (→ see "When you cannot connect") |

### When you cannot connect

The last line of the warning at the top left has a number.
A **symmetric NAT** is a router that uses a different outside port for each destination.
It is common in university and company networks and some mobile connections, and you cannot connect unless the other player's port is open.

| Number | Cause | What to do |
|---|---|---|
| 1 | Packets from the opponent do not arrive (the cause is unknown; you also see this when the network blocks UDP) | Turn on detailed logs, try again, and both players send the `logs` folder to the developer (→ see "Reporting bugs") |
| 2 | Your opponent is behind a symmetric NAT and your port is not open | Open your port (→ see "Opening a port") |
| 3 | You are behind a symmetric NAT | Ask your opponent to open their port (→ see "Opening a port") |
| 4 | Both players are behind symmetric NATs | Use IPv6 or a virtual LAN, for example (→ see "When both players are behind symmetric NATs") |
| 5 | Packets from the opponent arrive, but you cannot connect | Both players choose "Stop waiting", then one makes a new code with "Create play code" and sends it to the opponent right away. If that does not help, send the logs as in 1 |

**Opening a port**

Do one of these.

- **Use UPnP**: Turn on UPnP in your router's settings.
  The tool opens and closes the port automatically.
  Note that other apps in your home will also be able to open ports.
- **Open it by hand**: Forward a UDP port on your router and set `bind` in `HiganRTool.ini` to that number.
  For `bind = auto:17723`, forward UDP 17723 to this PC.
  You can close it when you are done.

**When both players are behind symmetric NATs**

You can play in any of these ways.

- Both players use a connection with IPv6 (IPv6 is used by default).
- One player connects from another network (such as a home connection).
- Both players join a virtual LAN and play over LAN (→ see "Using a virtual LAN (VPN)").

### Reporting bugs

Please tell the developer about bugs.
You can use GitHub Issues, Twitter (reply directly to @Sinus_lunicus_) or Discord (message makocchan. directly).
If you zip the `logs` folder inside the `HiganRTool` folder and attach it, the cause is easier to find.

**Taking detailed logs** (only when asked, or for numbers 1 and 5 when you cannot connect)

1. Change `detail = 0` under `[log]` in `HiganRTool.ini` to `detail = 1` and start again.
2. Reproduce the problem.
3. Close the game, zip the `logs` folder and send it.
4. Set `detail` back to `0`.

There is one log file per day, and files older than 3 days are deleted automatically.
Please zip them soon.
Names, Windows user names and IP addresses are not written to the logs.
Even so, please avoid posting them as they are where anyone can see them.

### Current limitations

- Only ver.1.50a is supported.
- You cannot run more than one copy of the game at once.
- It cannot be used together with other tools for this game (netplay tools, practice tools).
  This tool keeps 60.000 fps itself, so you do not need a frame timing tool either.
- You cannot connect on a network that blocks UDP.
- From mainland China, you may be unable to reach the room server (random matches, room matches and the watch list) without a VPN.
  Connection codes, LAN and watch codes still work.
- The D-pad of a gamepad first connected in the middle of a match works after you return to the character select screen or the menu.
- When playing with two keyboards, keys from remote control tools (such as Parsec) and on-screen keyboards are all treated as one keyboard.
- On Linux (Wine), starting may time out.
  Run `wineserver -k` and start again.
- On Wine for Mac (CrossOver), the game cannot start in fullscreen.
  Use windowed mode.


## Replay Repair Tool

This tool fixes replays that were saved by v1.0.0 or earlier and desync on playback.
You do not need it if you have only used v1.1.0 or later.

Replays desync when the two players used different charge settings (slow / charge) in the match.

1. Run `HiganRTool_replay_fix.exe`.
2. Choose with "Choose replays" or "Choose a folder".
   You can also drag and drop them.
   When you choose a folder, all replays inside it (up to 4 levels down) are loaded.
3. For each replay, the names of the two players and the charge settings stored in it are shown.
   Switch between replays with "Prev" and "Next".
4. Under "New", choose the settings the two players actually used in that match.
5. Press one of these to fix with the settings you chose.
   - "Fix this replay": Fixes the replay on screen.
   - "Fix the whole folder the same way": Fixes every replay in the same folder with the same settings.
6. Copy the fixed replays into the game's `replay` folder and play them back to check.

- The original files are not changed.
  Fixed replays are saved with the same file name in `fix_replay\<original folder name>\<1P setting>-<2P setting>\`, one level above the original folder.
  Existing files with the same name are not overwritten.
  Example: fixing `Replay_HiganRTool\Alice vs Bob\th9_ud0008.rpy` as 1P charge / 2P slow makes `Replay_HiganRTool\fix_replay\Alice vs Bob\charge-slow\th9_ud0008.rpy`.
- If you do not know the settings, make both (1P slow / 2P charge, and the reverse) and play both to compare.
- If neither player changed the setting along the way, you can fix a whole `<1P> vs <2P>` folder at once.
- Replays saved by v1.1.0 or later and replays already fixed by this tool are skipped because they need no fix.
  Replays not saved by HiganRTool cannot be fixed.
- You can switch the language of the window with "Language" at the top right.


## How it works

### Delay

Delay holds back your input a little so that both players' inputs line up on the same frame.
1F (1 frame) is about 16.7 ms.
A smaller value makes the controls feel less delayed, and a larger value means fewer rollbacks and stops.

auto picks the value like this.

- **delay netcode**: 1F per about 33 ms of round trip
- **rollback netcode**: 1F per about 67 ms of round trip

When the ping is low and stable, it is 0F.
It is reviewed only at the start of a match and when you press Ctrl+9, and never changes in the middle of a match.
At the start of a match, it changes only in these cases so that it does not vary from match to match.

- **Up**: When the round-trip time is more than 5 ms past the boundary
- **Down**: When it was below the boundary for 2 matches in a row

### Netcode

**rollback netcode (rollback, default)**

- For frames where the opponent's input has not arrived yet, the game predicts "the same input as just before" and keeps going.
- When the input arrives, it goes back to that frame and runs again with the real input.
  If the prediction was right, nothing changes on screen.
- When a prediction was wrong, bullets or the opponent may appear to jump.

**delay netcode (delay)**

- It waits until the opponent's input arrives.
- Nothing appears to jump, but it stops more easily when the connection becomes unstable.

With either netcode, the random state and life of the two games are compared regularly. If they desync, the match is stopped and a sound plays.

### Network

Match inputs are exchanged directly between the two PCs (UDP), not through a server.
Servers are used in these cases.

- To find an opponent or a match to watch
- To accept spectators
- To ask for your own global IP address (STUN)
- To check for updates

### What the tool does to the game

- When starting the game, it loads the DLL and rewrites only fixed places in memory.
  It first checks that they match ver.1.50a, and writes nothing if they do not.
- It does not change the game's exe, settings or save data.
  In the game folder, it writes only inside the `Replay_HiganRTool` folder.
  The one exception is a replay saved from the game's own menu: a mark showing it was played with HiganRTool is added to the end of the file (the data used for playback is not changed).

### Safety

**What others can see**

- The two players can see each other's global IP addresses.
- Spectators can see the host's global IP address.
  When spectators relay, the spectator who relays and the spectator who receives the relay can also see each other's.
- Anyone can watch random matches, so spectators you do not know can see the host's global IP address too.
- Connection codes also contain a global IP address.
  Do not give connection codes to people you do not know.

**Protection of traffic**

- Match and spectator traffic is encrypted with a one-time key made for each connection.
  Even the developer, who runs the room server, cannot read it.
- Inputs or disconnects sent by someone pretending to be your opponent are detected with an authentication tag and discarded.

**The room server**

- It is run by the developer on Cloudflare.
  Over encrypted traffic (HTTPS), it receives room names, connection codes and the information shown in the lists (such as player names), and only passes them to the opponent or spectators.
  No records are kept.
- Connection codes pass through the server, so the design cannot prevent the server from handing over a fake code and sitting in between.
  If that worries you, create connection codes and send them to each other yourselves (→ see "Connection codes").

**UPnP**

- Only while waiting, during a match and while relaying as a spectator, the tool asks your router to open the listening port.
  It closes the port afterwards.
  If it could not be closed, it expires after 1 hour.
- On routers that do not accept a time limit, it asks without one.
  If the tool crashes then, a mapping named "HiganRTool" stays on the router, but the tool takes it over at the next start and removes it on exit.
- If you do not use it, set `upnp = off`.

**Outgoing queries**

- Every time it starts, the tool checks for updates once (the room server and GitHub).
- When connecting, it asks STUN servers (Cloudflare and Google) for your global IP address.
  It asks every 15 seconds until you are connected.
  In a match that allows spectators, the host keeps asking during the match too.
- If you only play without opening the menu, nothing is sent other than the update check.

**Update files**

- The tool verifies the developer's signature and the hashes (SHA-256), and does not use files that do not match or versions older than the current one.


<!-- zip:skip -->
## Changelog

Changes in each version are listed in [CHANGELOG.en.md](CHANGELOG.en.md).
<!-- /zip:skip -->


## About the use of AI

The code of this tool was written by AI (Claude).
The technical document (TECHNICAL.md on GitHub) was also written by AI, so that I and outside engineers can check and understand the design.
That is also why the tool is open source: to make the design public.

I decide what to build, how it is designed, and what to prioritize (such as minimizing latency and the security design).
I also make the decisions that come up during implementation, such as how it behaves, the on-screen wording, the controls, and how latency is handled.
In addition, when testing with the actual game, I play real matches myself and with friends, and read the logs to decide what needs to be fixed.

I referred to how other netplay tools such as adonis and Ju.N.Owen work, but did not copy their code.

I have a basic knowledge of computers, but I am still learning the standard approaches to rollback, netcode for competitive games, and network protocols, through technical documents, web searches and advice from friends, so there may be places where my understanding or the implementation falls short.
It comes with no warranty, as stated in the license, but I take responsibility for this tool and intend to keep maintaining it as far as I can.
Thank you for your understanding.


<!-- zip:skip -->
## For developers

The specification (sync, networking, connections, the room server, logs) is explained in [TECHNICAL.en.md](TECHNICAL.en.md).

### Build

Requirements: [Rust](https://rustup.rs/) (`rustup target add i686-pc-windows-msvc`) and Visual Studio Build Tools (used as the linker).
The game is 32-bit, so the build targets 32-bit Windows (set in `.cargo/config.toml`).

```
cargo build --release
```

This produces `higanrtool_loader.exe` (launcher) and `higanrtool.dll` (main part) in `target\i686-pc-windows-msvc\release\`.
Rename them to `HiganRTool.exe` and `HiganRTool.dll` and put them in the same folder.

- Your own builds cannot connect to the released zip (the build identification is compared before connecting).
  Your own builds can connect to each other.
- If you distribute a modified build, set your own build number with the `HIGANR_BUILD_NUMBER` environment variable (→ see "License" and [TECHNICAL.en.md](TECHNICAL.en.md)).
- The room server (`src/server`) runs on Cloudflare Workers.
- This repository runs tests with GitHub Actions on every push and pull request (the Rust tests, the release build and the server tests).
  Some tests, such as verification on the actual game, run only in the development environment (the data they read is not in this repository).
- Updates of dependencies (Rust crates, the server's npm packages and GitHub Actions) are checked weekly by Dependabot and are taken in after the tests pass.
<!-- /zip:skip -->


## License

<!-- zip:skip -->
[GPL-3.0](./LICENSE)
<!-- /zip:skip -->
<!-- zip:only
GPL-3.0 (with an exception for Team Shanghai Alice; see `LICENSE.txt`).
-->
Team Shanghai Alice may use, modify and redistribute this software without being bound by the terms of the GPL.

Modified versions are subject to additional terms under GPL-3.0 section 7(c) (the authoritative text is in `LICENSE`).

- Modified versions must not misrepresent themselves as the original.
  In particular, a modified version must not present the build identification of an official release (the build number and the values derived from the official binaries) to other users or to the room server.
- Modified versions must be clearly marked as different from the original, for example by a different name or version name.
- The room server is run by the developer.
  Modified versions may use it only if they do not change how the connection works and they follow the terms above.
  The developer may refuse connections when these terms are not followed or when the use causes problems for the server.
<!-- zip:only
Licenses of other software bundled with this tool are in `THIRD_PARTY_LICENSES.txt`.
-->


<!-- zip:skip -->
## Author

Mako-th

<https://github.com/Mako-th/HiganRTool>
<!-- /zip:skip -->
