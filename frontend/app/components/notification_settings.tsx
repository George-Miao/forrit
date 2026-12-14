import {
  type NotificationSettings,
  type NotificationSettingsUpdate,
  updateNotificationSettings,
  useNotificationSettings,
} from 'app/client'
import Button from 'app/ui/button'
import Icon from 'app/ui/icon'
import Resize from 'app/ui/resize'
import {
  type FormEvent,
  useEffect,
  useId,
  useMemo,
  useRef,
  useState,
} from 'react'

type SavedDestination = NotificationSettings['destinations'][number]
type DestinationInput = NotificationSettingsUpdate['destinations'][number]
type Kind = DestinationInput['kind']
type AddressField = 'endpoint' | 'target' | 'sender'

type Provider = {
  label: string
  fields: {
    key: AddressField
    label: string
    type?: 'url'
    required?: boolean
    placeholder?: string
  }[]
  credentialLabel: string
  needsCredential?: boolean
}

const providers: Record<Kind, Provider> = {
  ntfy: {
    label: 'ntfy',
    fields: [
      {
        key: 'endpoint',
        label: '服务器地址',
        type: 'url',
        placeholder: 'https://ntfy.sh',
      },
      { key: 'target', label: '主题', required: true },
    ],
    credentialLabel: '访问令牌',
  },
  telegram: {
    label: 'Telegram',
    fields: [
      {
        key: 'endpoint',
        label: 'API 地址',
        type: 'url',
        placeholder: 'https://api.telegram.org',
      },
      { key: 'target', label: '聊天 ID 或频道名', required: true },
    ],
    credentialLabel: '机器人令牌',
    needsCredential: true,
  },
  discord: {
    label: 'Discord',
    fields: [{ key: 'sender', label: '发送者名称' }],
    credentialLabel: 'Discord Webhook 地址',
    needsCredential: true,
  },
  gotify: {
    label: 'Gotify',
    fields: [
      { key: 'endpoint', label: '服务器地址', type: 'url', required: true },
    ],
    credentialLabel: '应用令牌',
    needsCredential: true,
  },
  slack: {
    label: 'Slack',
    fields: [],
    credentialLabel: 'Slack Webhook 地址',
    needsCredential: true,
  },
  pushover: {
    label: 'Pushover',
    fields: [
      {
        key: 'endpoint',
        label: 'API 地址',
        type: 'url',
        placeholder: 'https://api.pushover.net/1/messages.json',
      },
      { key: 'target', label: '用户或群组密钥', required: true },
    ],
    credentialLabel: '应用令牌',
    needsCredential: true,
  },
  smtp: {
    label: 'SMTP',
    fields: [
      {
        key: 'endpoint',
        label: 'SMTP 地址（smtp:// 或 smtps://）',
        type: 'url',
        required: true,
      },
      { key: 'sender', label: '发件人地址', required: true },
      { key: 'target', label: '收件人地址', required: true },
    ],
    credentialLabel: 'SMTP 密码',
    needsCredential: true,
  },
  webhook: {
    label: 'Webhook',
    fields: [
      { key: 'endpoint', label: 'Webhook 地址', type: 'url', required: true },
    ],
    credentialLabel: 'Bearer 令牌',
  },
}

const providerOptions = Object.entries(providers)
const emptyAddress = { endpoint: '', target: '', sender: '' }
const inputClass =
  'ui-focus w-full min-w-0 rounded-md border border-edge bg-surface px-3 py-2 text-sm disabled:bg-background disabled:text-muted'

type DestinationFields = typeof emptyAddress & {
  id: string
  kind: Kind
  credential?: string
}

type DestinationDraft = DestinationFields & {
  always: boolean
  saved?: SavedDestination
}

type Draft = {
  mode: NotificationSettings['mode']
  destinations: DestinationDraft[]
}

function createDraft(settings: NotificationSettings): Draft {
  const positions = new Map<string, number>()
  for (const id of settings.always) positions.set(id, positions.size)
  for (const id of settings.order) positions.set(id, positions.size)
  const destinations = settings.destinations.map((saved) => {
    const { id, kind, endpoint, target, sender } = saved
    return {
      id,
      kind,
      endpoint,
      target,
      sender,
      always: (positions.get(id) ?? positions.size) < settings.always.length,
      saved,
    }
  })
  destinations.sort(
    (left, right) =>
      (positions.get(left.id) ?? positions.size) -
      (positions.get(right.id) ?? positions.size),
  )
  return { mode: settings.mode, destinations }
}

type DestinationEditorProps = {
  destination: DestinationDraft
  name: string
  fallback: boolean
  canMoveUp: boolean
  canMoveDown: boolean
  onChange: (patch: Partial<DestinationFields>) => void
  onAlwaysChange: (control: HTMLInputElement) => void
  onMove: (offset: -1 | 1, control: HTMLButtonElement) => void
  onRemove: (control: HTMLButtonElement) => void
}

function DestinationEditor({
  destination,
  name,
  fallback,
  canMoveUp,
  canMoveDown,
  onChange,
  onAlwaysChange,
  onMove,
  onRemove,
}: DestinationEditorProps) {
  return (
    <fieldset
      aria-label={name}
      className="ui-panel m-0 min-w-0 px-5 py-4"
    >
      <div className="mb-3 flex items-center justify-between gap-3">
        <h3 className="m-0 min-w-0 break-words text-base font-600">
          {name}
        </h3>
        <Button
          aria-label={`删除：${name}`}
          onClick={(event) => onRemove(event.currentTarget)}
          type="button"
          variant="danger"
        >
          <Icon name="trash" />
          删除
        </Button>
      </div>
      <Resize>
        <TargetFields destination={destination} onChange={onChange} />
        {fallback ? (
          <div className="mt-4 flex flex-wrap items-center justify-between gap-3">
            <label className="flex items-center gap-2 text-sm">
              <input
                checked={destination.always}
                className="ui-focus accent-accent"
                onChange={(event) => onAlwaysChange(event.currentTarget)}
                type="checkbox"
              />
              始终发送
            </label>
            {canMoveUp || canMoveDown ? (
              <div className="flex gap-2">
                <Button
                  aria-label={`上移：${name}`}
                  className="aria-disabled:opacity-45"
                  disabled={!canMoveUp}
                  focusableWhenDisabled
                  onClick={(event) => onMove(-1, event.currentTarget)}
                  type="button"
                >
                  上移
                </Button>
                <Button
                  aria-label={`下移：${name}`}
                  className="aria-disabled:opacity-45"
                  disabled={!canMoveDown}
                  focusableWhenDisabled
                  onClick={(event) => onMove(1, event.currentTarget)}
                  type="button"
                >
                  下移
                </Button>
              </div>
            ) : null}
          </div>
        ) : null}
      </Resize>
    </fieldset>
  )
}

function TargetFields({
  destination,
  onChange,
}: Pick<DestinationEditorProps, 'destination' | 'onChange'>) {
  const credentialDescription = useId()
  const { kind, saved, credential } = destination
  const provider = providers[kind]
  const storedCredential = saved?.credential_set === true
  const clearingCredential = credential === ''
  const changedAddress =
    storedCredential &&
    (kind !== saved.kind ||
      destination.endpoint !== saved.endpoint ||
      destination.target !== saved.target ||
      destination.sender !== saved.sender)

  return (
    <div className="grid items-start gap-4 sm:grid-cols-2">
      {!saved ? (
        <label className="grid gap-1 text-sm">
          目标名称
          <input
            autoFocus
            className={inputClass}
            onChange={(event) => onChange({ id: event.currentTarget.value })}
            placeholder="例如：我的手机"
            required
            type="text"
            value={destination.id}
          />
        </label>
      ) : null}
      <label className="grid gap-1 text-sm">
        目标类型
        <select
          className={inputClass}
          onChange={(event) => {
            const next = event.currentTarget.value as Kind
            const address = saved && next === saved.kind ? saved : emptyAddress
            onChange({
              kind: next,
              endpoint: address.endpoint,
              target: address.target,
              sender: address.sender,
              credential: undefined,
            })
          }}
          value={kind}
        >
          {providerOptions.map(([value, option]) => (
            <option key={value} value={value}>
              {option.label}
            </option>
          ))}
        </select>
      </label>
      {provider.fields.map((field) => (
        <label className="grid gap-1 text-sm" key={field.key}>
          {field.label}
          <input
            className={inputClass}
            onChange={(event) =>
              onChange({ [field.key]: event.currentTarget.value })
            }
            placeholder={field.placeholder}
            required={field.required}
            type={field.type ?? 'text'}
            value={destination[field.key]}
          />
        </label>
      ))}
      <div className="grid gap-2">
        <label className="grid gap-1 text-sm">
          {provider.credentialLabel}
          <input
            aria-describedby={credentialDescription}
            autoComplete="new-password"
            className={inputClass}
            disabled={clearingCredential}
            onChange={(event) =>
              onChange({ credential: event.currentTarget.value || undefined })
            }
            required={
              changedAddress ||
              (provider.needsCredential && saved?.kind !== kind)
            }
            type="password"
            value={credential ?? ''}
          />
        </label>
        <p className="m-0 text-sm text-muted" id={credentialDescription}>
          {changedAddress
            ? '发送地址或目标类型已更改，请重新输入或清除已存凭据。'
            : storedCredential
              ? '已设置凭据。留空可保留。'
              : '未设置凭据。'}
        </p>
        {storedCredential ? (
          <label className="flex items-center gap-2 text-sm">
            <input
              checked={clearingCredential}
              className="ui-focus accent-accent"
              onChange={(event) =>
                onChange({
                  credential: event.currentTarget.checked ? '' : undefined,
                })
              }
              type="checkbox"
            />
            保存时清除凭据
          </label>
        ) : null}
      </div>
    </div>
  )
}

function SettingsForm({
  settings,
  onSave,
}: {
  settings: NotificationSettings
  onSave: (update: NotificationSettingsUpdate) => Promise<void>
}) {
  const initial = useMemo(() => createDraft(settings), [settings])
  const [draft, setDraft] = useState<Draft | null>(null)
  const [saving, setSaving] = useState(false)
  const [message, setMessage] = useState('')
  const [error, setError] = useState('')
  const { mode, destinations } = draft ?? initial
  const multiple = destinations.length > 1
  const fallback = multiple && mode === 'fallback'
  const [creating, setCreating] = useState<DestinationDraft | null>(null)
  const addButton = useRef<HTMLButtonElement>(null)
  const focusAfterEdit = useRef<HTMLElement | 'add' | null>(null)

  useEffect(() => {
    const control = focusAfterEdit.current
    focusAfterEdit.current = null
    if (control === 'add') addButton.current?.focus()
    else control?.focus()
  }, [draft, creating])

  function edit(change: (current: Draft) => Draft) {
    setError('')
    setMessage('')
    setDraft((current) => change(current ?? initial))
  }

  function addDestination() {
    setMessage('')
    setCreating({ ...emptyAddress, id: '', kind: 'ntfy', always: false })
  }

  function changeDestination(index: number, patch: Partial<DestinationFields>) {
    edit((current) => {
      const next = [...current.destinations]
      next[index] = { ...next[index], ...patch }
      return { ...current, destinations: next }
    })
  }

  function changeAlways(index: number, control: HTMLInputElement) {
    const { checked } = control
    if (document.activeElement === control) focusAfterEdit.current = control
    edit((current) => {
      const next = [...current.destinations]
      const [destination] = next.splice(index, 1)
      const firstRegular = checked ? next.findIndex((item) => !item.always) : -1
      next.splice(firstRegular < 0 ? next.length : firstRegular, 0, {
        ...destination,
        always: checked,
      })
      return { ...current, destinations: next }
    })
  }

  function moveDestination(
    index: number,
    offset: -1 | 1,
    control: HTMLButtonElement,
  ) {
    if (document.activeElement === control) focusAfterEdit.current = control
    edit((current) => {
      const next = [...current.destinations]
      const item = next[index]
      next[index] = next[index + offset]
      next[index + offset] = item
      return { ...current, destinations: next }
    })
  }

  function cancel() {
    setCreating(null)
    setDraft(null)
    setError('')
    focusAfterEdit.current = 'add'
  }

  function removeDestination(index: number, control: HTMLButtonElement) {
    if (document.activeElement === control)
      focusAfterEdit.current = 'add'
    edit((current) => ({
      ...current,
      destinations: current.destinations.filter((_, i) => i !== index),
    }))
  }

  async function save(event: FormEvent<HTMLFormElement>) {
    event.preventDefault()
    setMessage('')
    const update: NotificationSettingsUpdate = {
      mode,
      destinations: [],
      always: [],
      order: [],
    }
    const ids = new Set<string>()
    const targets = creating ? [...destinations, creating] : destinations
    for (const destination of targets) {
      const { kind, endpoint, target, sender, credential } = destination
      const id = destination.saved?.id ?? destination.id.trim()
      if (!id) {
        setError('请输入目标名称。')
        return
      }
      if (ids.has(id)) {
        setError(`目标名称“${id}”已使用。`)
        return
      }

      ids.add(id)
      update.destinations.push({
        id,
        kind,
        endpoint,
        target,
        sender,
        ...(credential === undefined ? {} : { credential }),
      })
      const group = destination.always ? update.always : update.order
      group.push(id)
    }
    setError('')
    setSaving(true)
    try {
      await onSave(update)
      setCreating(null)
      setDraft(null)
      setMessage('通知设置已保存')
    } catch {
      setError('无法保存通知设置，请检查输入后重试。')
    } finally {
      setSaving(false)
    }
  }

  return (
    <form aria-label="通知设置" className="grid min-w-0 gap-5" onSubmit={save}>
      <fieldset
        className="m-0 min-w-0 space-y-5 border-0 p-0"
        disabled={saving}
      >
        <section className="ui-panel overflow-hidden">
          <div className="flex items-start justify-between gap-4 px-5 py-4">
            <div>
              <h2 className="m-0 text-lg font-600">通知目标</h2>
              <p className="mb-0 mt-1 text-sm text-muted">配置通知目标</p>
            </div>
            <Button
              disabled={!!draft}
              onClick={(event) => {
                // A double click must not cancel the form it just opened.
                if (event.detail > 1) return
                if (creating) cancel()
                else addDestination()
              }}
              ref={addButton}
              type="button"
            >
              {creating ? null : <Icon name="plus" />}
              {creating ? '取消' : '添加目标'}
            </Button>
          </div>
          <Resize>
            {creating ? (
              <div className="grid gap-4 border-t border-edge p-5">
                <TargetFields
                  destination={creating}
                  onChange={(patch) => {
                    setError('')
                    setCreating({ ...creating, ...patch })
                  }}
                />
                <div className="flex items-center justify-end gap-3">
                  {error ? (
                    <p className="m-0 mr-auto text-sm text-danger" role="alert">
                      {error}
                    </p>
                  ) : null}
                  <Button type="submit" variant="primary">
                    {saving ? '正在创建…' : '创建'}
                  </Button>
                </div>
              </div>
            ) : null}
          </Resize>
        </section>
      </fieldset>
      <fieldset
        className="m-0 min-w-0 space-y-5 border-0 p-0 empty:hidden"
        disabled={saving || !!creating}
      >
        {multiple ? (
          <div className="ui-panel grid gap-3 px-5 py-4 sm:grid-cols-[minmax(12rem,0.8fr)_minmax(16rem,1.2fr)]">
            <label className="font-500" htmlFor="notification-mode">
              发送模式
            </label>
            <div>
              <select
                aria-describedby="notification-mode-description"
                className={inputClass}
                id="notification-mode"
                onChange={(event) => {
                  const next =
                    event.currentTarget.value === 'fallback' ? 'fallback' : 'all'
                  edit((current) => ({ ...current, mode: next }))
                }}
                value={mode}
              >
                <option value="all">全部发送</option>
                <option value="fallback">按顺序发送</option>
              </select>
              <p
                className="mb-0 mt-2 text-sm text-muted"
                id="notification-mode-description"
              >
                {fallback
                  ? '发送失败时尝试下一个目标。勾选「始终发送」的目标会单独发送。'
                  : '每个目标都会收到通知。'}
              </p>
            </div>
          </div>
        ) : null}
        {destinations.length ? (
          <ol className="m-0 grid list-none gap-5 p-0" role="list">
            {destinations.map((destination, index) => (
              <li className="min-w-0" key={destination.id}>
                <DestinationEditor
                  canMoveDown={
                    destinations[index + 1]?.always === destination.always
                  }
                  canMoveUp={
                    destinations[index - 1]?.always === destination.always
                  }
                  destination={destination}
                  fallback={fallback}
                  name={destination.id}
                  onAlwaysChange={(control) => changeAlways(index, control)}
                  onChange={(patch) => changeDestination(index, patch)}
                  onMove={(offset, control) =>
                    moveDestination(index, offset, control)
                  }
                  onRemove={(control) => removeDestination(index, control)}
                />
              </li>
            ))}
          </ol>
        ) : null}
      </fieldset>
      {draft || message ? (
        <div className="flex flex-wrap items-center justify-end gap-3">
          {error ? (
            <p className="m-0 mr-auto text-sm text-danger" role="alert">
              {error}
            </p>
          ) : null}
          <span className="text-sm text-muted" role="status">
            {saving ? '正在保存…' : message}
          </span>
          {draft ? (
            <>
              <Button disabled={saving} onClick={cancel} type="button">
                取消
              </Button>
              <Button disabled={saving} type="submit" variant="primary">
                保存通知设置
              </Button>
            </>
          ) : null}
        </div>
      ) : null}
    </form>
  )
}

export default function NotificationSettingsPanel() {
  const { data, error, isLoading, mutate } = useNotificationSettings()

  return (
    <div className="grid gap-4">
      {isLoading ? <p role="status">正在加载通知设置…</p> : null}
      {error ? (
        <div className="flex flex-wrap items-center gap-3">
          <p className="m-0 text-sm text-danger" role="alert">
            无法加载通知设置。请稍后重试。
          </p>
          <Button onClick={() => void mutate()} type="button">
            重试
          </Button>
        </div>
      ) : null}
      {data ? (
        <SettingsForm
          onSave={async (update) => {
            const saved = await updateNotificationSettings(update)
            await mutate(saved, { revalidate: false })
          }}
          settings={data}
        />
      ) : null}
    </div>
  )
}
