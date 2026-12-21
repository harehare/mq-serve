import { useState, useEffect, useRef } from 'react'
import { X } from 'lucide-react'
import type { Heading } from '../../lib/markdown'

interface Props {
  headings: Heading[]
  scrollContainer: React.RefObject<HTMLDivElement | null>
  width: number
  onWidthChange: (w: number) => void
  onClose: () => void
}

export default function Toc({ headings, scrollContainer, width, onWidthChange, onClose }: Props) {
  const [activeId, setActiveId] = useState<string>('')
  const activeRef = useRef<HTMLAnchorElement>(null)

  useEffect(() => {
    const root = scrollContainer.current
    if (!root || headings.length === 0) return

    const elements = headings
      .map((h) => root.querySelector<HTMLElement>(`#${CSS.escape(h.id)}`))
      .filter((el): el is HTMLElement => el !== null)

    if (elements.length === 0) return

    const observer = new IntersectionObserver(
      (entries) => {
        const visible = entries.filter((e) => e.isIntersecting)
        if (visible.length > 0) {
          setActiveId(visible[0].target.id)
        }
      },
      { root, rootMargin: '-8px 0px -85% 0px', threshold: 0 },
    )

    elements.forEach((el) => observer.observe(el))
    return () => observer.disconnect()
  }, [headings, scrollContainer])

  // Auto-scroll active TOC item into view
  useEffect(() => {
    activeRef.current?.scrollIntoView({ block: 'nearest' })
  }, [activeId])

  const handleClick = (e: React.MouseEvent<HTMLAnchorElement>, id: string) => {
    e.preventDefault()
    const root = scrollContainer.current
    const target = root?.querySelector<HTMLElement>(`#${CSS.escape(id)}`)
    if (target) {
      target.scrollIntoView({ behavior: 'smooth', block: 'start' })
      setActiveId(id)
    }
  }

  // Drag the left edge to resize; the width persists once the drag ends.
  const [dragWidth, setDragWidth] = useState<number | null>(null)

  const startResize = (e: React.PointerEvent<HTMLDivElement>) => {
    e.preventDefault()
    const startX = e.clientX
    const startW = width
    const clamp = (w: number) => Math.min(600, Math.max(140, w))
    let current = startW
    const onMove = (ev: PointerEvent) => {
      current = clamp(startW + (startX - ev.clientX))
      setDragWidth(current)
    }
    const onUp = () => {
      document.removeEventListener('pointermove', onMove)
      document.removeEventListener('pointerup', onUp)
      document.body.style.userSelect = ''
      setDragWidth(null)
      onWidthChange(current)
    }
    document.body.style.userSelect = 'none'
    document.addEventListener('pointermove', onMove)
    document.addEventListener('pointerup', onUp)
  }

  if (headings.length === 0) return null

  return (
    <nav className="toc" style={{ width: dragWidth ?? width }}>
      <div className="toc-resizer" onPointerDown={startResize} title="Drag to resize" />
      <div className="toc-header">
        <span className="toc-title">Contents</span>
        <button className="toc-close" onClick={onClose} title="Close table of contents">
          <X size={13} />
        </button>
      </div>
      <ul className="toc-list">
        {headings.map((h) => {
          const isActive = activeId === h.id
          return (
            <li key={h.id} className={`toc-item toc-h${h.level}`}>
              <a
                ref={isActive ? activeRef : null}
                href={`#${h.id}`}
                className={isActive ? 'active' : ''}
                onClick={(e) => handleClick(e, h.id)}
              >
                {h.text}
              </a>
            </li>
          )
        })}
      </ul>
    </nav>
  )
}
