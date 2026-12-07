# imgpeek

See images and video frames in your terminal, and inline in the Claude Code
chat.

imgpeek is a small Rust CLI that draws pictures with the
[kitty graphics protocol](https://sw.kovidgoyal.net/kitty/graphics-protocol/),
plus a Claude Code mod that gives Claude a `show` tool. When Claude takes a
browser screenshot, renders a chart or extracts a video frame, it shows you
the picture in the conversation instead of naming a file path.

![Claude Code showing a dashboard screenshot and a video frame inline](docs/claude-code.png)

Run `/imgpeek-view` to see the pictures full-window. In Claude Code's
fullscreen layout you can also click one:

![The full-window viewer](docs/viewer.png)

## Install

```sh
cargo install --locked --git https://github.com/danielyj147/imgpeek
```

This needs Rust 1.88 or newer. Video frames also need `ffmpeg` on your PATH.

To add the Claude Code mod, run this at the prompt of a Claude Code session
in your terminal:

```
/plugin install imgpeek --marketplace danielyj147/imgpeek
```

Answer `y` to add the marketplace, then pick a scope. From a shell, the same
install is `claude plugin install imgpeek --marketplace danielyj147/imgpeek`.
The mod calls the `imgpeek` CLI, so install that first.

## Use it in a shell

![imgpeek drawing a screenshot and a video frame in a terminal](docs/cli.png)

```sh
imgpeek shot.png photo.heic clip.mov   # draw at the cursor
imgpeek -H 20 shot.png                 # at most 20 rows tall
imgpeek -t 1:05 clip.mov               # the frame at 1:05 (or 12.5, or 40%)
imgpeek --close                        # close the preview pane
```

| Option | Effect |
| --- | --- |
| `-w COLS`, `-H ROWS` | Largest size in terminal cells |
| `-t T` | Video frame: `10%` (default), `12.5` seconds, or `1:05` |
| `-p`, `--split right\|below` | Use the preview pane even with a terminal attached |
| `--no-caption` | Skip the name and size line |

Formats: PNG, JPEG, GIF, WebP, BMP, TIFF and QOI. On macOS, HEIC, AVIF, PSD
and RAW also work, through `sips`. Any video ffmpeg reads works.

When there's no terminal to draw on, as with an agent's tool runner or a
script, imgpeek opens a preview pane beside the calling pane and draws there.
It can open that pane in tmux, Rex and Ghostty; so far it has been tested in
Rex. Later calls reuse the same pane.

## Use it in Claude Code

With the mod installed, Claude calls `show` whenever it has something visual
for you. You can also ask: "show me the screenshot", "what does frame 30s of
that video look like?". The pictures sit under the tool call, with a caption,
and scroll with the conversation.

- **Bigger inline.** Ask Claude to show it bigger. It calls `show` again with
  more rows, up to 60.
- **Full-window.** `/imgpeek-view` opens a viewer on the latest picture.
  - `p` and `n` page through every picture shown this session.
  - `o` opens the file in your default app, which plays videos.
  - `q` or Esc closes the viewer.
- **Click.** In Claude Code's fullscreen layout (`/tui fullscreen`), clicking a
  picture opens it in the viewer. The classic layout sends no clicks to Claude
  Code, so use `/imgpeek-view` there.

## What your terminal needs

imgpeek needs a terminal that speaks the kitty graphics protocol, such as
kitty, Ghostty, or a multiplexer that passes the protocol through.

For the pictures in the Claude Code chat, Claude Code has to decide that your
terminal can draw them. Claude Code 2.1.337 decides yes on its own only when
the terminal's version reply (XTVERSION) names kitty 0.28+ or Ghostty. I
worked this out by inspecting that version's behaviour; it isn't documented,
so it may change. Anywhere else, such as another terminal or a multiplexer
with its own name, turn it on yourself in `~/.claude/settings.json`, then
restart Claude Code:

```json
{ "env": { "CLAUDE_CODE_FORCE_TERMINAL_IMAGES": "1" } }
```

Inside tmux, also set `allow-passthrough on` and `focus-events on`, which
Claude Code checks for. I haven't tested tmux yet.

If the terminal can't draw the pictures, you see each caption line only.

## Tested on

macOS, with Claude Code 2.1.337:

| Terminal | CLI | Claude Code chat | Viewer |
| --- | --- | --- | --- |
| Ghostty 1.4.0 | Yes | Yes, with no setting | Yes: `/imgpeek-view`, and click in the fullscreen layout |
| Rex 1.0.0-preview.1, a multiplexer built on libghostty | Yes | Yes, with `CLAUDE_CODE_FORCE_TERMINAL_IMAGES=1` | Yes: `/imgpeek-view` |
| kitty | Not yet tested | Not yet tested | Not yet tested |
| tmux | Not yet tested | Not yet tested | Not yet tested |

On Linux the CLI builds but hasn't been tested yet. Reports are welcome.

The screenshots above are from Ghostty, with Claude Code in its fullscreen
layout.

## How it works

**In a shell.** imgpeek keeps decoding off the hot path where it can.
- **Near-display-size PNGs.** It reads only the size and lets the terminal
  read the file itself.
- **Videos.** ffmpeg writes one scaled frame to a cache. MP4 and MOV
  durations come from the `mvhd` box, so there's no ffprobe call.
- **Other images.** They're decoded, turned upright from EXIF, shrunk to fit
  and sent through shared memory.
- **Fallback.** When the terminal refuses a file or shared memory, as over
  SSH, imgpeek sends the PNG inline in the escape codes.
- **Confirmation.** imgpeek waits for the terminal to confirm each picture.
  tmux swallows those replies, so there imgpeek reports the picture as
  unconfirmed.
- **tmux.** imgpeek wraps the escapes for passthrough and draws with Unicode
  placeholders, so pictures move with the text.

**In Claude Code.** The mod lets Claude Code draw.
- `imgpeek --prepare` turns each file into a fixed PNG in the cache, at most
  1 MiB. It prints the picture's size and the terminal's cell size as JSON.
- The mod sizes a box of cells to the picture's aspect ratio. It hands the
  PNG to Claude Code's `Image` element, which writes the escape codes in its
  own frames.
- Claude Code takes up to 2 MiB of PNG per drawing. Beyond that, the mod
  passes file paths, which only terminals that read files from disk can draw.
- The viewer asks for a larger snapshot, up to 1.9 MB, sized to the window.

The cache is `~/Library/Caches/imgpeek` on macOS. Elsewhere it's
`$XDG_CACHE_HOME/imgpeek`, or `~/.cache/imgpeek`. It keeps the newest 512
files.

| Path | Contents |
| --- | --- |
| `src/` | The CLI: terminal I/O, protocol encoding, media loading, the preview pane, `--prepare` |
| `mod/` | The Claude Code mod: the `show` tool, its transcript row, the viewer, tests |
| `.claude-plugin/marketplace.json` | Makes this repository a plugin marketplace |

Run the tests with `cargo test`, then `claude plugin test mod` and
`claude plugin validate .`.

## License

MIT or Apache-2.0, at your option.
