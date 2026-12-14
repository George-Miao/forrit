import WidthLimit from './width_limit'

export interface PageHeaderProps {
  label?: string
  children: React.ReactNode
}

export default function PageHeader({ children, label }: PageHeaderProps) {
  return (
    <header
      className="border-b border-edge bg-surface pb-8 pt-4 shadow-[0_1px_2px_rgb(0_0_0/10%)]"
      data-page-header
    >
      <WidthLimit>
        <div className="flex min-h-44 flex-col items-start">
          {label ? (
            <nav aria-label="面包屑" className="text-sm font-600 text-text">
              <span aria-current="page">{label}</span>
            </nav>
          ) : null}
          <div className="flex w-full flex-1 items-end pt-6">{children}</div>
        </div>
      </WidthLimit>
    </header>
  )
}
