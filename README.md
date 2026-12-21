# newrecord

A light, free game recorder for League of Legends, made for Arena.
It records every game on its own and marks your kills, ultimates, Flashes, close calls and rounds on the timeline.
Then you can jump straight to the moments you want and cut clips.

**[Download newrecord for Windows](https://github.com/BelugaWhale/newrecord/releases/latest/download/newrecord-setup.exe)**

<p align="center">
  <a href="posters/records-every-game.jpg"><img src="posters/records-every-game.jpg" width="32%" alt="Records every game: the library with three recorded Arena games"></a>
  <a href="posters/every-moment-marked.jpg"><img src="posters/every-moment-marked.jpg" width="32%" alt="Every moment, marked: the Markers menu over a replay and its timeline"></a>
  <a href="posters/replay-last-60-seconds.jpg"><img src="posters/replay-last-60-seconds.jpg" width="32%" alt="Replay the last 60 seconds in game with Ctrl+F6, bookmark a moment with Ctrl+F3"></a>
</p>

<p align="center">
  <a href="posters/arenasweats-overlay.jpg"><img src="posters/arenasweats-overlay.jpg" width="32%" alt="The ArenaSweats overlay on your clips, with its switch in the top bar"></a>
  <a href="posters/smaller-files.jpg"><img src="posters/smaller-files.jpg" width="32%" alt="45% smaller files: 1.3 GB against 2.3 GB for Outplayed, one 25-minute game"></a>
  <a href="posters/light-built-in-rust.jpg"><img src="posters/light-built-in-rust.jpg" width="32%" alt="Light, built in Rust: 10 times less RAM and 47 times less CPU than Outplayed with Overwolf"></a>
</p>

[See it all in one image](posters/showcase.jpg)

## What it does

- Records each League game from start to end: 1080p60, with separate audio tracks for the game, your desktop (Discord, music) and your microphone.
- Marks kills, deaths, assists and Arena rounds (with the arena's name, who you fought, and whether you won). Click a marker to jump there.
- Marks your ultimates and Flashes, one marker per cast, and your close calls: a fight you lived through under 10% health, or a kill you got nearly dead.
- Replays the last 60 seconds while you're still in the game: press **Ctrl+F6**. **Ctrl+F3** bookmarks a moment.
- Shows the keys you pressed on replays and saved clips, with your own key binds: abilities, summoner spells, items and ward. One switch hides them.
- Trims and saves clips.
- Small files: on RTX 40 series cards it records 10-bit AV1, about 45% smaller than Outplayed's recordings.
- Keeps your library to a size you choose. The oldest games go to Recently deleted first, and favourites are never removed.
- Shows the ArenaSweats overlay in replays if you use it.
- Tells you when a new version is out, and updates itself in one click.
- Runs quietly in the tray and uses under 10% of one CPU core while recording.

## Lighter than Outplayed

![newrecord vs Outplayed: recordings 45% smaller, 10 times less RAM and 47 times less CPU with the app open](comparison.png)

newrecord is written in Rust and records with your graphics card's video encoder. In the tray it uses about 10 MB of RAM; its window only runs while it's open.

## Requirements

- Windows 10 or 11, 64-bit
- A graphics card with a current driver:
  - NVIDIA: GTX 900 series or newer. AV1 needs an RTX 40 series or newer; older cards record H.264.
  - AMD and Intel (Arc too): new in 0.1.5 and not yet tested on a real AMD or Intel card. newrecord tries the card's encoder when it starts and tells you if it can't record. If you try one, please [say how it went](https://github.com/BelugaWhale/newrecord/issues).
- Ultimate and Flash markers need a 16:9 screen and League's HUD Scale at 21 (Settings, Interface) for now. Other HUD sizes are coming; every other marker works at any size.

## Install

1. Download [newrecord-setup.exe](https://github.com/BelugaWhale/newrecord/releases/latest/download/newrecord-setup.exe).
2. Run it. Windows may say it protected your PC, because the app isn't signed yet: click **More info**, then **Run anyway**.
3. newrecord starts in the tray. Play a game; it records by itself.

Recordings go to `Videos\newrecord` (you can change this in Settings).
To uninstall, use Windows' **Installed apps**. Your recordings are kept.

## Source code

newrecord is open-source under the [GNU General Public License v3](LICENSE). The code is all here:

- `core`: recording (Windows screen capture, NVENC or Windows' own encoder, audio) and the markers
- `app`: the tray app (Tauri) and its web UI
- `cli`: a command-line recorder for testing

To build it you need Windows 10 or 11, Rust 1.86 or newer, and Node.js. Run `npx @tauri-apps/cli@2 build` in the `app` folder; the installer lands in `target\release\bundle\nsis`.

The champion icons in `app/ui/assets/champions` belong to Riot Games. The fonts are under the SIL Open Font License (`app/ui/fonts/OFL.txt`).

## Privacy

Your recordings and key presses stay on your PC. newrecord has no account, sends nothing about you anywhere and has no ads.
When you open its window, it asks GitHub for the newest version's number so it can tell you about updates, and it downloads the new version from there if you press Update app. As with any website, GitHub sees your IP address.
It reads League's own local game data (the same data the client shows you) to place its markers.
For ultimate and Flash markers, and to time your key presses, it looks at your ability and item icons in its own recording.
During a game, while League is in front, it notes when you press your ability, summoner spell, item, ward, role and recall keys. It finds out which keys those are from League's own settings files.
The presses are saved next to the recording, on your PC. Other keys are never saved, and it leaves out what you type in chat as well as it can tell.
You can turn this off in Settings (Key presses). It then only notes your ultimate and summoner spell keys, for the markers.
It never touches the game's memory and draws nothing over the game.

---

newrecord isn't endorsed by Riot Games and doesn't reflect the views or opinions of Riot Games or anyone officially involved in producing or managing Riot Games properties. Riot Games, and all associated properties are trademarks or registered trademarks of Riot Games, Inc.
