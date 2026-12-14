import { Link, type MetaFunction } from '@remix-run/react'
import { markNotificationsRead, useNotifications } from 'app/client'
import PageHeader from 'app/components/page_header'
import WidthLimit from 'app/components/width_limit'
import Button from 'app/ui/button'
import { useState } from 'react'

export const meta: MetaFunction = () => [{ title: '通知 | Forrit' }]

const deliveryLabels: Record<string, string> = {
  pending: '等待发送',
  sent: '已投递',
  failed: '投递失败',
  uncertain: '投递结果未知',
  cancelled: '已取消投递',
  none: '仅站内通知',
}

export default function Notifications() {
  const { data, error, isLoading, isValidating, mutate, setSize, size } =
    useNotifications()
  const [marking, setMarking] = useState(false)
  const [message, setMessage] = useState('')
  const [markError, setMarkError] = useState(false)
  const items = data?.flatMap((page) => page.items) ?? []
  const next = data?.at(-1)?.next
  const loadingMore = isValidating && size > (data?.length ?? 0)
  const hasUnread = Boolean(next) || items.some((item) => !item.read)

  async function markRead(id?: string) {
    setMarking(true)
    setMarkError(false)
    setMessage('')
    try {
      await markNotificationsRead(id)
      await mutate()
      setMessage(id === undefined ? '所有通知已标为已读' : '通知已标为已读')
    } catch {
      setMarkError(true)
    } finally {
      setMarking(false)
    }
  }

  return (
    <>
      <PageHeader>
        <h1 className="m-0 text-4xl font-600 text-[rgb(28_31_35/80%)]">通知</h1>
      </PageHeader>
      <WidthLimit className="grid gap-4 py-8" maxWidth="960px">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <span className="text-sm text-muted" role="status">
            {isLoading
              ? '正在加载通知…'
              : loadingMore
                ? '正在加载更多通知…'
                : marking
                  ? '正在更新已读状态…'
                  : message}
          </span>
          <Button
            disabled={!hasUnread || marking || loadingMore}
            onClick={() => void markRead()}
            type="button"
          >
            全部标为已读
          </Button>
        </div>
        {markError ? (
          <p className="m-0 text-sm text-danger" role="alert">
            无法更新已读状态，请重试。
          </p>
        ) : null}
        {error ? (
          <div className="flex flex-wrap items-center gap-3">
            <p className="m-0 text-sm text-danger" role="alert">
              无法加载通知。
            </p>
            <Button
              disabled={isValidating || marking}
              onClick={() => void mutate()}
              type="button"
            >
              重试
            </Button>
          </div>
        ) : null}
        {items.length ? (
          <ul
            className="m-0 list-none divide-y divide-edge rounded-md border border-edge bg-surface p-0"
            role="list"
          >
            {items.map((item) => (
              <li
                className="flex flex-wrap items-center justify-between gap-3 p-4"
                key={item.id}
              >
                <div className="min-w-0 flex-1">
                  <Link
                    className="ui-focus break-words rounded font-600 no-underline hover:underline"
                    to={`/entry/${encodeURIComponent(item.entry_id)}`}
                  >
                    {item.title}
                  </Link>
                  <div className="mt-2 flex flex-wrap items-center gap-x-3 gap-y-1 text-sm text-muted">
                    <span className={item.read ? '' : 'font-600 text-text'}>
                      {item.read ? '已读' : '未读'}
                    </span>
                    <span>{deliveryLabels[item.delivery] ?? item.delivery}</span>
                    <time dateTime={item.created_at}>
                      {new Date(item.created_at).toLocaleString('zh-CN')}
                    </time>
                  </div>
                </div>
                {!item.read ? (
                  <Button
                    aria-label={`标为已读：${item.title}`}
                    className="shrink-0"
                    disabled={marking || loadingMore}
                    onClick={() => void markRead(item.id)}
                    type="button"
                  >
                    标为已读
                  </Button>
                ) : null}
              </li>
            ))}
          </ul>
        ) : data && !error ? (
          <p className="my-8 text-center text-muted">暂无通知</p>
        ) : null}
        {next && !error ? (
          <div className="flex justify-center">
            <Button
              disabled={isValidating || marking}
              onClick={() => void setSize(size + 1)}
              type="button"
            >
              加载更多
            </Button>
          </div>
        ) : null}
      </WidthLimit>
    </>
  )
}
