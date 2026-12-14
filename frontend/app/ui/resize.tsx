import { type ReactNode, useLayoutEffect, useRef } from 'react'

export default function Resize({
  children,
  className,
  switchKey,
}: {
  children: ReactNode
  className?: string
  switchKey?: string
}) {
  const content = useRef<HTMLDivElement>(null)
  const activeKey = useRef(switchKey)

  useLayoutEffect(() => {
    activeKey.current = switchKey
  }, [switchKey])

  useLayoutEffect(() => {
    const inner = content.current!
    const outer = inner.parentElement!
    const reduced = window.matchMedia('(prefers-reduced-motion: reduce)')
    let animation: Animation | undefined
    // A tab container tracks its children but only animates tab switches.
    let measuredKey = activeKey.current
    let height: number | undefined
    const observer = new ResizeObserver(([entry]) => {
      if (!entry.contentRect.width) {
        height = undefined
        animation?.cancel()
        return
      }
      const next = entry.contentRect.height
      const previous = height
      height = next
      const key = activeKey.current
      const running = animation?.playState === 'running'
      const animate = key === undefined || measuredKey !== key || running
      measuredKey = key
      if (!animate || previous === undefined || previous === next) return
      const from = running ? outer.getBoundingClientRect().height : previous
      animation?.cancel()
      if (reduced.matches) return
      const frames: PropertyIndexedKeyframes = {
        height: [`${from}px`, `${next}px`],
      }
      if (key === undefined) {
        frames.overflow = ['clip', 'clip']
      } else if (next > from) {
        // Leave room for card shadows while revealing taller panels.
        frames.clipPath = ['inset(-2rem)', 'inset(-2rem)']
      }
      animation = outer.animate(frames, {
        duration: 340,
        easing: 'cubic-bezier(0.33, 0, 0.67, 1)',
      })
    })
    observer.observe(inner)
    return () => {
      observer.disconnect()
      animation?.cancel()
    }
  }, [])

  return (
    <div className={className}>
      <div className="flow-root" ref={content}>
        {children}
      </div>
    </div>
  )
}
