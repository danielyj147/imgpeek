import { expect, test } from 'claude-code/testing'

// The hooks below stand for the engine and the imgpeek CLI: nothing runs.

const SHOW = 'mcp__imgpeek__show'
/** A 1×1 PNG: what `$.fs.read` hands back for any cache file. */
const PNG = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=='

const shown = (name: string) => ({
  path: `/pics/${name}`,
  file: `/cache/${name}`,
  width: 1200,
  height: 600,
  label: `${name}  1200×600 PNG  25 KB`,
  cell: [8, 16],
})

const ROW = {
  plugin: 'imgpeek',
  component: 'ToolUse',
  props: {
    tool_use_id: 't1',
    tool: SHOW,
    input: { paths: ['/pics/a.png', '/pics/gone.png', '/pics/b.png'] },
    isRunning: false,
    isErrored: false,
    isInterrupted: false,
    output: JSON.stringify({
      images: [shown('a.png'), { path: '/pics/gone.png', error: '/pics/gone.png: not found' }, shown('b.png')],
      rows: 20,
    }),
  },
} as const

const VIEWER = {
  plugin: 'imgpeek',
  component: 'Pane',
  requestId: 'viewer',
  props: {
    title: 'imgpeek',
    isFocused: true,
    bodyColumns: 120,
    placement: 'full',
    scroll: { offset: 0, bodyRows: 40 },
    view: {},
  },
} as const

/** A command typed at the prompt. */
const TYPED = { origin: { kind: 'composer' }, presentation: { isFullscreen: true, columns: 120 } } as const

// eslint-disable-next-line @typescript-eslint/no-explicit-any
function engine(on: any) {
  const runs: string[][] = []
  const opens: Record<string, unknown>[] = []
  on('fs.read', () => ({ value: { base64: PNG } }))
  on('ui.open', (_: unknown, e: Record<string, unknown>) => {
    opens.push(e)
    return { value: { isPlaced: true } }
  })
  on('ui.close', () => ({ value: undefined }))
  on('session.info', () => ({ value: { platform: 'macos' } }))
  on('command.register', () => ({ value: { command: 'imgpeek-view' } }))
  on('tool.register', () => ({ value: { tool: SHOW } }))
  on('session.start', (_: unknown, e: { cwd: string }) => ({ cwd: e.cwd }))
  on('process.run', (_: unknown, e: { argv: readonly string[] }) => {
    runs.push([...e.argv])
    if (e.argv[0] !== 'imgpeek') {
      return { value: { exitCode: 0, stdout: '', stderr: '' } }
    }
    const lines = e.argv.slice(e.argv.indexOf('--') + 1).map(path => {
      const name = path.split('/').pop() ?? ''
      return JSON.stringify({ path, file: `/cache/big-${name}`, width: 2400, height: 1200, label: `${name}  big`, cell: [8, 16] })
    })
    return { value: { exitCode: 0, stdout: `${lines.join('\n')}\n`, stderr: '' } }
  })
  return { runs, opens }
}

test('a click on a picture opens it full-window, sharper, and pages through the call', async ($, on) => {
  const { runs, opens } = engine(on)

  for (const surface of ['terminal', 'desktop'] as const) {
    runs.length = 0
    opens.length = 0
    const row = await $.ui.mount({ ...ROW, surface })
    // Each picture is a card that names itself by its file.
    expect(await row.findAll({ type: 'Button' })).toHaveLength(2)
    await row.press({ key: 'view-t1-2' })
    await row.unmount()

    expect(opens).toHaveLength(1)
    expect(opens[0]).toMatchObject({ id: 'viewer', placement: 'full', closeOnEscape: true, rows: 50 })
    // The viewer asks for a bigger snapshot than the chat's.
    const prep = runs.find(argv => argv[0] === 'imgpeek') ?? []
    expect(prep).toContain('--max-bytes')
    expect(prep.at(-1)).toBe('/pics/b.png')

    const pane = await $.ui.mount({ ...VIEWER, surface })
    const image = await pane.find({ type: 'Image' })
    expect(image?.props.alt).toBe('b.png  big')
    // Small pictures are enlarged: 2:1 in 8×16 cells is 4 columns a row.
    expect(image?.props.rows).toBe(30)
    expect(image?.props.columns).toBe(120)
    expect((await pane.find({ type: 'Text', text: /2\/2/ }))?.text).toBe('2/2  b.png  1200×600 PNG  25 KB')

    // Next wraps around to the first picture; the failed one is skipped.
    await pane.press({ key: 'next' })
    expect((await pane.find({ type: 'Image' }))?.props.alt).toBe('a.png  big')
    await pane.press({ key: 'open' })
    expect(runs.at(-1)).toEqual(['open', '--', '/pics/a.png'])
    await pane.unmount()
  }
})

test('/imgpeek-view pages through the session, and says so when it is empty', async ($, on) => {
  const { opens } = engine(on)
  await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })

  const none = await $.command.run({ command: 'imgpeek-view', args: '', ...TYPED })
  expect(none).toMatchObject({ text: expect.stringContaining('No pictures yet') })
  expect(opens).toHaveLength(0)

  await $.tool.run({ tool: SHOW, tool_use_id: 't2', paths: ['/pics/a.png', '/pics/b.png'] })
  await $.tool.run({ tool: SHOW, tool_use_id: 't3', paths: ['/pics/c.png', '/pics/a.png'] })
  const ran = await $.command.run({ command: 'imgpeek-view', args: '', ...TYPED })
  // Every picture of the session, a repeat moved to its latest place.
  expect(ran).toMatchObject({ text: 'Viewing the latest of 3 pictures: p and n page through them.' })
  expect(opens).toHaveLength(1)

  const pane = await $.ui.mount({ ...VIEWER, surface: 'terminal' })
  expect((await pane.find({ type: 'Image' }))?.props.alt).toBe('a.png  big')
  await pane.press({ key: 'prev' })
  expect((await pane.find({ type: 'Image' }))?.props.alt).toBe('c.png  big')
  await pane.press({ key: 'prev' })
  expect((await pane.find({ type: 'Image' }))?.props.alt).toBe('b.png  big')
  await pane.unmount()
})
