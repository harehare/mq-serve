import { useEffect, useRef } from 'react'

interface Options {
  /** Ordered list of visible file paths, used for J/K navigation. */
  files: string[]
  currentPath: string | null
  onSelect: (path: string) => void
}

function isEditable(el: EventTarget | null): boolean {
  const t = el as HTMLElement | null
  if (!t) return false
  return t.tagName === 'INPUT' || t.tagName === 'TEXTAREA' || t.tagName === 'SELECT' || t.isContentEditable
}

/**
 * Vim-style navigation:
 *   j/k scroll, h/l scroll horizontally, Ctrl-d/u (or d/u) half page,
 *   Ctrl-f/b page, gg/G top/bottom, J/K (or ]/[) next/previous file.
 */
export function useVimKeys({ files, currentPath, onSelect }: Options) {
  const stateRef = useRef({ files, currentPath, onSelect })
  stateRef.current = { files, currentPath, onSelect }

  useEffect(() => {
    let pendingG = false
    let timer: ReturnType<typeof setTimeout> | undefined

    const handler = (e: KeyboardEvent) => {
      if (e.metaKey || e.altKey || isEditable(e.target)) return
      if (document.querySelector('.zoom-overlay')) return
      const main = document.querySelector<HTMLElement>('.preview-main')
      if (!main) return

      const half = main.clientHeight / 2
      const step = 60
      const scroll = (dx: number, dy: number) => main.scrollBy({ left: dx, top: dy })
      const moveFile = (delta: number) => {
        const { files, currentPath, onSelect } = stateRef.current
        if (files.length === 0) return
        const idx = currentPath ? files.indexOf(currentPath) : -1
        const next = Math.min(files.length - 1, Math.max(0, idx + delta))
        if (next !== idx) onSelect(files[next])
      }

      const wasG = pendingG
      pendingG = false
      if (timer) clearTimeout(timer)

      if (e.ctrlKey) {
        switch (e.key) {
          case 'd': scroll(0, half); break
          case 'u': scroll(0, -half); break
          case 'f': scroll(0, main.clientHeight); break
          case 'b': scroll(0, -main.clientHeight); break
          default: return
        }
        e.preventDefault()
        return
      }

      switch (e.key) {
        case 'j': scroll(0, step); break
        case 'k': scroll(0, -step); break
        case 'h': scroll(-step, 0); break
        case 'l': scroll(step, 0); break
        case 'd': scroll(0, half); break
        case 'u': scroll(0, -half); break
        case 'G': main.scrollTo({ top: main.scrollHeight }); break
        case 'g':
          if (wasG) {
            main.scrollTo({ top: 0 })
          } else {
            pendingG = true
            timer = setTimeout(() => { pendingG = false }, 800)
          }
          break
        case 'J':
        case ']': moveFile(1); break
        case 'K':
        case '[': moveFile(-1); break
        default: return
      }
      e.preventDefault()
    }

    document.addEventListener('keydown', handler)
    return () => {
      document.removeEventListener('keydown', handler)
      if (timer) clearTimeout(timer)
    }
  }, [])
}
