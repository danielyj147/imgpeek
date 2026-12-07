import { atom, read, update } from 'claude-code'
import type { EngineInterface as Engine, Register } from 'claude-code'

import type { Viewer, ViewerItem } from '../types'

// Shows pictures inside the chat: a `show` tool whose row in the transcript
// draws each file as an `Image` (the kitty graphics protocol). The
// `imgpeek` CLI does the media work: it turns each file into an immutable,
// display-sized PNG in its cache and reports the terminal's cell size, and
// the row redraws from those cache files whenever the transcript does.
// A click on a picture opens it in a full-window viewer.

const SHOW = 'mcp__imgpeek__show'
const VIEWER = 'viewer'
const COMMAND = 'imgpeek-view'
const DEFAULT_ROWS = 20
/** PNG bytes the engine takes in one drawing. */
const PNG_BUDGET = 2 * 1024 * 1024
/** Bytes of the viewer's one picture: the whole drawing's budget, less a margin. */
const VIEW_BYTES = 1_900_000
/** Rows the viewer prepares for when no terminal size is known. */
const VIEW_ROWS = 50

// Change a tag when its value's fields change: a value stored under another
// tag (by an earlier version, which outlives a reload) reads as the initial.
const viewer = atom({ plugin: 'imgpeek', key: 'viewer' } as const, null, { shape: 'viewer-1' })
const recent = atom({ plugin: 'imgpeek', key: 'recent' } as const, [], { shape: 'recent-2' })
/** Pictures the viewer keeps for /imgpeek-view, newest last. */
const HISTORY = 100

type Input = { paths?: unknown; rows?: unknown; time?: unknown }

/** One line of `imgpeek --prepare` output. */
type Shown =
  | { path: string; file: string; width: number; height: number; label: string; cell: [number, number] }
  | { path: string; error: string }

/** What the transcript keeps for a call, and redraws from. */
type Output = { images: Shown[]; rows: number; time?: string }

export const register: Register = on => {
  on('session.start', async ($, e, next) => {
    await $.tool.register({
      name: 'show',
      title: 'Show',
      description:
        'Show the user images inline in this chat, drawn in their terminal under this call. ' +
        'Use it whenever you have something visual the user should see: a browser screenshot you saved, ' +
        'a generated or downloaded image, a rendered chart or diagram, a photo, or a video (one frame is shown). ' +
        'Prefer this to only naming a file path. Formats: PNG, JPEG, GIF, WebP, BMP, TIFF, QOI, HEIC/AVIF/RAW ' +
        '(macOS), and any video ffmpeg reads. If the user wants a picture bigger, call show again with more rows. ' +
        `They can also view pictures full-window: with /${COMMAND} in any layout, or by clicking one in Claude Code's ` +
        'fullscreen layout (/tui fullscreen).',
      inputSchema: {
        type: 'object',
        properties: {
          paths: {
            type: 'array',
            items: { type: 'string' },
            minItems: 1,
            description: 'Files to show, absolute or relative to the working directory.',
          },
          rows: {
            type: 'integer',
            minimum: 3,
            maximum: 60,
            description: `Height of each picture in terminal rows (default ${DEFAULT_ROWS}).`,
          },
          time: {
            type: 'string',
            description: 'For videos, which frame: "10%" (default), "12.5" seconds, or "1:05".',
          },
        },
        required: ['paths'],
      },
      isDeferred: false,
      isReadOnly: true,
    })
    try {
      await $.command.register({
        name: COMMAND,
        description: 'View the pictures shown in this session full-window, latest first',
      })
    } catch (err) {
      // Another command or skill of that name: clicks still open the viewer.
      $.ui.log(`imgpeek: no /${COMMAND} command: ${String(err)}`)
    }
    return next(e)
  })

  on('tool.run', { tool: SHOW }, async ($, e) => {
    const input = e as unknown as Input
    const paths = Array.isArray(input.paths) ? input.paths.filter((p): p is string => typeof p === 'string') : []
    if (paths.length === 0) {
      return { deny: 'show needs at least one path.' }
    }
    const rows = typeof input.rows === 'number' ? Math.min(60, Math.max(3, Math.round(input.rows))) : DEFAULT_ROWS
    const time = typeof input.time === 'string' && input.time !== '' ? input.time : undefined

    let images: Shown[]
    try {
      images = await prepare($, paths, rows, time)
    } catch (err) {
      return { deny: `show failed: ${String(err)}` }
    }

    const output: Output = time ? { images, rows, time } : { images, rows }
    const fresh = items(output)
    const same = (a: ViewerItem, b: ViewerItem) => a.path === b.path && a.time === b.time
    await update($, recent, list => [...list.filter(old => !fresh.some(n => same(n, old))), ...fresh].slice(-HISTORY))
    const lines = images.map(img =>
      'error' in img ? `not shown: ${img.error}` : `sent: ${img.path} (${img.label.replace(/\s{2,}/g, ', ')})`,
    )
    return {
      // A served tool's result is a string (or content blocks): the record
      // the row redraws from, as JSON. The model reads `content` instead.
      result: JSON.stringify(output),
      content: [
        {
          type: 'text',
          text:
            'Sent to the row under this call. A picture draws where the terminal shows images ' +
            '(kitty graphics); elsewhere only its caption line shows. To see one full-window the user runs ' +
            `/${COMMAND} (any layout), or clicks it in the fullscreen layout (/tui fullscreen).\n${lines.join('\n')}`,
        },
      ],
    }
  }).catch(($, e, next) => (next.called ? next(e) : { deny: 'show failed inside the imgpeek mod.' }))

  on('command.run', { command: COMMAND }, async $ => {
    const list = await read($, recent)
    if (list.length === 0) {
      return { text: `No pictures yet: /${COMMAND} views the pictures show has drawn in this session.` }
    }
    await view($, list, list.length - 1, VIEW_ROWS)
    return {
      text:
        list.length === 1
          ? `Viewing ${name(list[0]?.label ?? '')}.`
          : `Viewing the latest of ${list.length} pictures: p and n page through them.`,
    }
  })

  // The pictures go on the call's own row, so they draw both standalone and
  // in an unfolded group, and scroll with the transcript like text.
  on('ui.render', { component: 'ToolUse', props: { tool: SHOW } }, async ($, e, next) => {
    const row = await next(e)
    const { Box, Text, Image, Button } = $.ui.resolve(e)
    if (e.props.isErrored || e.props.isRunning || e.props.output === undefined) {
      return row
    }
    const output = record(e.props.output)
    if (!output) {
      // Not the record this mod stored: say what came back instead of nothing.
      const seen = JSON.stringify(e.props.output) ?? String(e.props.output)
      return (
        <Box flexDirection="column">
          {row}
          <Text dimColor>{`  imgpeek: unexpected stored result: ${seen.slice(0, 160)}`}</Text>
        </Box>
      )
    }

    const maxCols = Math.max(8, Math.min(255, (e.viewport?.columns ?? 100) - 4))
    const maxRows = Math.min(255, output.rows || DEFAULT_ROWS)
    const viewRows = Math.max(10, (e.viewport?.rows ?? VIEW_ROWS) - 3)
    const list = items(output)

    // Bytes rather than a path: the engine sends a file source only to a
    // terminal it has seen read raw files, and a terminal that reads PNG
    // files alone fails that probe. imgpeek keeps each picture under 1 MiB;
    // past the engine's 2 MiB of PNG per drawing, the rest go by path.
    const sources: (string | null)[] = []
    let spent = 0
    for (const img of output.images) {
      const bytes = 'error' in img ? null : await $.fs.read(img.file, { as: 'bytes' }).then(b => b.base64, () => null)
      const size = bytes ? (bytes.length * 3) / 4 : 0
      sources.push(bytes && spent + size <= PNG_BUDGET ? bytes : null)
      spent += sources.at(-1) ? size : 0
    }

    let shown = 0
    return (
      <Box flexDirection="column">
        {row}
        {output.images.map((img, i) => {
          if ('error' in img) {
            return (
              <Box key={`e${i}`} paddingLeft={2}>
                <Text color="red">{img.error}</Text>
              </Box>
            )
          }
          const { cols, rows } = cells(img, maxCols - 1, maxRows)
          const at = shown++
          // A card: a click anywhere on the picture or its caption opens the
          // viewer; the terminal bars the card's left column under the pointer.
          return (
            <Box key={`i${i}`} paddingLeft={1} marginTop={1}>
              <Button
                key={`view-${e.props.tool_use_id}-${i}`}
                label={`View ${name(img.label)} full-window`}
                onPress={() => view($, list, at, viewRows)}
              >
                <Box flexDirection="column">
                  <Image
                    source={sources[i] ? { png: sources[i] } : { file: img.file, format: 'png' }}
                    columns={cols}
                    rows={rows}
                    alt={img.label}
                  />
                  <Text dimColor>{img.label}</Text>
                </Box>
              </Button>
            </Box>
          )
        })}
      </Box>
    )
  })

  // The stored record is for redrawing, not reading: the row above already
  // shows each picture with its caption. Errors and ctrl+o draw as usual.
  on('ui.render', { component: 'ToolResult', props: { tool: SHOW } }, async ($, e, next) => {
    if (e.props.isErrored || e.props.isExpanded || !record(e.props.output)) {
      return next(e)
    }
    const { Box } = $.ui.resolve(e)
    return <Box />
  })

  // The viewer: one picture as large as the pane allows, its caption, and
  // keys to page through the call's pictures or open the file itself.
  on('ui.render', { component: 'Pane', requestId: VIEWER }, async ($, e) => {
    const { Box, Text, Image, Button } = $.ui.resolve(e)
    const v = await read($, viewer)
    const item = v?.items[v.index]
    if (!v || !item) {
      return <Text dimColor>{`No picture to view. Click one in the chat, or run /${COMMAND}.`}</Text>
    }
    const many = v.items.length > 1
    const cols = Math.max(8, Math.min(255, e.props.bodyColumns))
    const rows = Math.max(3, Math.min(255, e.props.scroll.bodyRows - 2))

    let body
    if (v.error) {
      body = <Text color="red">{v.error}</Text>
    } else if (!v.picture) {
      body = <Text dimColor>{`Loading ${name(item.label)}…`}</Text>
    } else {
      const pic = v.picture
      const bytes = await $.fs.read(pic.file, { as: 'bytes' }).then(b => b.base64, () => null)
      const fit = fill(pic, cols, rows)
      body = (
        <Image
          source={bytes && (bytes.length * 3) / 4 <= PNG_BUDGET ? { png: bytes } : { file: pic.file, format: 'png' }}
          columns={fit.cols}
          rows={fit.rows}
          alt={pic.label}
        />
      )
    }

    return (
      <Box flexDirection="column">
        <Box height={rows} alignItems="center" justifyContent="center">
          {body}
        </Box>
        <Text dimColor>{many ? `${v.index + 1}/${v.items.length}  ${item.label}` : item.label}</Text>
        <Box flexDirection="row" columnGap={3}>
          {many && (
            <Button key="prev" plain hotkey="p" onPress={() => step($, -1)}>
              previous
            </Button>
          )}
          {many && (
            <Button key="next" plain hotkey="n" onPress={() => step($, 1)}>
              next
            </Button>
          )}
          <Button key="open" plain hotkey="o" onPress={() => reveal($, item.path)}>
            open in default app
          </Button>
          <Button key="close" plain hotkey="q" role="dismiss" onPress={() => $.ui.close({ id: VIEWER })}>
            close (esc)
          </Button>
        </Box>
      </Box>
    )
  })
}

/** Runs `imgpeek --prepare` and reads its lines; throws when nothing came of it. */
async function prepare($: Engine, paths: string[], rows: number, time?: string, maxBytes?: number) {
  const argv = ['imgpeek', '--prepare', '-H', String(rows)]
  if (time) {
    argv.push('-t', time)
  }
  if (maxBytes) {
    argv.push('--max-bytes', String(maxBytes))
  }
  argv.push('--', ...paths)

  let ran
  try {
    ran = await $.process.run(argv, { timeoutMs: 120_000 })
  } catch (err) {
    throw new Error(`could not run imgpeek (is it installed on PATH?): ${String(err)}`)
  }
  const images: Shown[] = ran.stdout
    .split('\n')
    .filter((line: string) => line.startsWith('{'))
    .map((line: string) => JSON.parse(line) as Shown)
  // A path imgpeek couldn't even resolve is reported on stderr only.
  for (const line of ran.stderr.split('\n')) {
    if (line.startsWith('imgpeek: ')) {
      images.push({ path: line.slice(9).split(':')[0] ?? '', error: line.slice(9) })
    }
  }
  if (images.length === 0) {
    throw new Error(ran.stderr.trim() || `imgpeek exited ${ran.exitCode}`)
  }
  return images
}

/** The pictures of a call the viewer can page through: those that drew. */
function items(output: Output): ViewerItem[] {
  return output.images.flatMap(img =>
    'error' in img ? [] : [output.time ? { path: img.path, label: img.label, time: output.time } : { path: img.path, label: img.label }],
  )
}

/** Opens the viewer on `list[index]`, then makes its large snapshot. */
async function view($: Engine, list: ViewerItem[], index: number, rows: number) {
  await update($, viewer, () => ({ items: list, index, rows }))
  // The whole window in the fullscreen layout; else the tallest seat above
  // the prompt the layout spares (left to itself it opens a third).
  await $.ui.open({ id: VIEWER, title: 'viewer', placement: 'full', rows: rows + 3, focus: true, closeOnEscape: true })
  await load($, index)
}

/** Moves the viewer `delta` pictures along, wrapping around. */
async function step($: Engine, delta: number) {
  const v = await read($, viewer)
  if (v && v.items.length > 1) {
    await load($, (v.index + delta + v.items.length) % v.items.length)
  }
}

/** Shows picture `index`, and its large snapshot once imgpeek has made it. */
async function load($: Engine, index: number) {
  const v = await read($, viewer)
  const item = v?.items[index]
  if (!v || !item) {
    return
  }
  await update($, viewer, cur => (cur ? { items: cur.items, index, rows: cur.rows } : cur))
  let shown: Shown | undefined
  let failed = ''
  try {
    ;[shown] = await prepare($, [item.path], v.rows, item.time, VIEW_BYTES)
  } catch (err) {
    failed = String(err)
  }
  await update($, viewer, cur => {
    // Paged on, or closed, while imgpeek worked: this snapshot is stale.
    if (!cur || cur.index !== index || cur.items[index]?.path !== item.path) {
      return cur
    }
    const base = { items: cur.items, index, rows: cur.rows }
    if (!shown || 'error' in shown) {
      return { ...base, error: shown && 'error' in shown ? shown.error : failed || 'imgpeek printed nothing' }
    }
    const { file, width, height, cell, label } = shown
    return { ...base, picture: { file, width, height, cell, label } }
  })
}

/** Opens the file in the system's own viewer or player. */
async function reveal($: Engine, path: string) {
  const { platform } = await $.session.info()
  const argv = platform === 'macos' ? ['open', '--', path] : ['xdg-open', path]
  const ran = await $.process.run(argv, { timeoutMs: 10_000 }).catch((err: unknown) => ({ exitCode: -1, stderr: String(err) }))
  if (ran.exitCode !== 0) {
    $.ui.toast(`imgpeek: could not open ${path}: ${ran.stderr.trim() || `exit ${ran.exitCode}`}`)
  }
}

/** The file name a caption starts with. */
function name(label: string) {
  return label.split('  ')[0] ?? label
}

/** The record a call stored, or null for anything else. */
function record(stored: unknown): Output | null {
  let value = stored
  if (typeof stored === 'string') {
    try {
      value = JSON.parse(stored)
    } catch {
      return null
    }
  }
  const out = value as Output | null
  return out && typeof out === 'object' && Array.isArray(out.images) ? out : null
}

type Sized = { width: number; height: number; cell: [number, number] }

/** Columns per row that keep a picture's aspect in this terminal's cells. */
function aspect(img: Sized) {
  const [cw, ch] = img.cell[0] > 0 && img.cell[1] > 0 ? img.cell : [8, 16]
  return img.width / cw / (img.height / ch)
}

/**
 * The cell box for a picture in the chat: as tall as `maxRows` allows,
 * narrowed to `maxCols`, never past its natural size, keeping its aspect in
 * this terminal's cells (the terminal stretches the picture to fill the box).
 */
function cells(img: Sized, maxCols: number, maxRows: number) {
  const ch = img.cell[1] > 0 ? img.cell[1] : 16
  // Small cells are points on a HiDPI screen: two pixels to a point.
  const dpr = ch < 24 ? 2 : 1
  const natural = Math.ceil(img.height / (ch * dpr))
  return box(aspect(img), maxCols, Math.max(1, Math.min(maxRows, natural)))
}

/** The cell box for the viewer: the largest that fits, small pictures enlarged. */
function fill(img: Sized, maxCols: number, maxRows: number) {
  return box(aspect(img), maxCols, maxRows)
}

function box(aspect: number, maxCols: number, maxRows: number) {
  let rows = Math.max(1, maxRows)
  let cols = Math.max(1, Math.round(rows * aspect))
  if (cols > maxCols) {
    cols = maxCols
    rows = Math.max(1, Math.round(cols / aspect))
  }
  return { cols: Math.min(255, cols), rows: Math.min(255, rows) }
}
