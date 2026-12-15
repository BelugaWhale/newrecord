# newrecord

A light, free game recorder for League of Legends, made for Arena.
It records every game on its own and marks your kills, deaths, assists and rounds on the timeline.
Then you can jump straight to the moments you want and cut clips.

**[Download newrecord for Windows](https://github.com/BelugaWhale/newrecord/releases/latest/download/newrecord-setup.exe)**

## What it does

- Records each League game from start to end: 1080p60, with separate audio tracks for the game, your desktop (Discord, music) and your microphone.
- Marks kills, deaths, assists and Arena rounds (with the arena's name, who you fought, and whether you won). Click a marker to jump there.
- Replays the last 60 seconds while you're still in the game: press **Ctrl+F6**. **Ctrl+F3** bookmarks a moment.
- Trims and saves clips.
- Small files: on RTX 40 series cards it records AV1, about 40% smaller than usual at the same quality.
- Keeps your library to a size you choose. The oldest games go to Recently deleted first, and favourites are never removed.
- Shows the ArenaSweats overlay in replays if you use it.
- Runs quietly in the tray and uses about 5% of one CPU core while recording.

## Requirements

- Windows 10 or 11, 64-bit
- An NVIDIA graphics card (GTX 900 series or newer) with a current driver. AV1 needs an RTX 40 series or newer; other cards record H.264.

## Install

1. Download [newrecord-setup.exe](https://github.com/BelugaWhale/newrecord/releases/latest/download/newrecord-setup.exe).
2. Run it. Windows may say it protected your PC, because the app isn't signed yet: click **More info**, then **Run anyway**.
3. newrecord starts in the tray. Play a game; it records by itself.

Recordings go to `Videos\newrecord` (you can change this in Settings).
To uninstall, use Windows' **Installed apps**. Your recordings are kept.

## Privacy

Everything stays on your PC. newrecord has no account, sends no data anywhere and has no ads.
It reads League's own local game data (the same data the client shows you) to place its markers.
It never touches the game's memory and draws nothing over the game.

---

newrecord isn't endorsed by Riot Games and doesn't reflect the views or opinions of Riot Games or anyone officially involved in producing or managing Riot Games properties. Riot Games, and all associated properties are trademarks or registered trademarks of Riot Games, Inc.
