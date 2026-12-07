/** One picture the viewer can page to: a file `show` drew, and the frame for a video. */
export type ViewerItem = { path: string; label: string; time?: string }

/** A large snapshot of the viewer's current picture, as `imgpeek --prepare` made it. */
export type ViewerPicture = { file: string; width: number; height: number; cell: [number, number]; label: string }

/** The full-window viewer: the pictures it pages through, and which one is up. */
export type Viewer = {
  items: ViewerItem[]
  index: number
  /** Terminal rows the snapshot is prepared for. */
  rows: number
  /** Absent while the snapshot is being made. */
  picture?: ViewerPicture
  error?: string
}

declare module 'claude-code' {
  interface PluginState {
    imgpeek: {
      viewer: Shaped<Viewer | null>
      /** The pictures `show` drew this session, newest last, for /imgpeek-view. */
      recent: Shaped<ViewerItem[]>
    }
  }
}
