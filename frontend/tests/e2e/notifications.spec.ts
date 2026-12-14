import { expect, test } from '@playwright/test'
import type { NotificationSettings, NotificationSettingsUpdate } from 'app/client'

test('marks notifications read across cursor pages from the mobile inbox', async ({
  page,
}) => {
  await page.setViewportSize({ width: 375, height: 800 })
  const notices = ['最新更新', '较早更新', '最早更新'].map((title, index) => ({
    id: `notice-${index}`,
    title,
    entry_id: `entry-${index}`,
    created_at: '2026-01-01T00:00:00Z',
    read: false,
    delivery: 'sent',
  }))
  const readRequests: unknown[] = []

  await page.route('**/api/config', (route) =>
    route.fulfill({
      json: { revision: 1, fields: [], sources: [], warnings: [] },
    }),
  )
  await page.route(/\/api\/notifications(?:\?.*)?$/, (route) => {
    const cursor = new URL(route.request().url()).searchParams.get('cursor')
    const index = cursor === null ? 0 : Number(cursor)
    return route.fulfill({
      json: {
        items: [notices[index]],
        next: index < notices.length - 1 ? String(index + 1) : null,
      },
    })
  })
  await page.route('**/api/notifications/read', (route) => {
    const read = route.request().postDataJSON() as { id?: string }
    readRequests.push(read)
    for (const notice of notices) {
      if (read.id === undefined || notice.id === read.id) notice.read = true
    }
    return route.fulfill({ json: true })
  })

  await page.goto('/config')
  await page.getByRole('link', { name: '通知', exact: true }).click()
  await expect(page.getByRole('link', { name: '最新更新' })).toHaveAttribute(
    'href',
    '/entry/entry-0',
  )

  await expect(page.getByRole('navigation', { name: '面包屑' })).toHaveCount(0)
  const first = page.getByRole('listitem').filter({ hasText: '最新更新' })
  await first.getByRole('button', { name: '标为已读：最新更新' }).click()
  await expect(first.getByText('已读', { exact: true })).toBeVisible()
  await expect(page.getByRole('button', { name: '全部标为已读' })).toBeEnabled()

  await page.getByRole('button', { name: '加载更多' }).click()
  const second = page.getByRole('listitem').filter({ hasText: '较早更新' })
  await expect(second.getByText('未读', { exact: true })).toBeVisible()
  await expect(first.getByText('已读', { exact: true })).toBeVisible()

  await page.getByRole('button', { name: '全部标为已读' }).click()
  await expect(second.getByText('已读', { exact: true })).toBeVisible()
  await page.getByRole('button', { name: '加载更多' }).click()
  const third = page.getByRole('listitem').filter({ hasText: '最早更新' })
  await expect(third.getByText('已读', { exact: true })).toBeVisible()
  expect(readRequests).toEqual([{ id: 'notice-0' }, {}])
})

test('allows only one unsaved notification target at a time', async ({
  page,
}) => {
  await page.setViewportSize({ width: 375, height: 800 })
  await page.route('**/api/config', (route) =>
    route.fulfill({
      json: { revision: 1, fields: [], sources: [], warnings: [] },
    }),
  )
  await page.route('**/api/notifications/settings', (route) => {
    if (route.request().method() === 'PUT') {
      const update: NotificationSettingsUpdate = route.request().postDataJSON()
      return route.fulfill({
        json: {
          ...update,
          destinations: update.destinations.map((item) => ({
            ...item,
            credential_set: false,
          })),
        },
      })
    }
    return route.fulfill({
      json: { mode: 'all', destinations: [], always: [], order: [] },
    })
  })

  await page.goto('/config/notification')
  const form = page.getByRole('form', { name: '通知设置' })
  const add = form.getByRole('button', { name: '添加目标' })
  const save = form.getByRole('button', { name: '保存通知设置' })
  const mode = form.getByLabel('发送模式')
  await expect(add).toBeVisible()
  await expect(save).toBeHidden()
  await expect(mode).toBeHidden()
  await add.dblclick()
  await expect(add).toBeHidden()
  await expect(form.getByLabel('目标名称')).toHaveCount(1)
  const creator = form.locator('section').filter({ hasText: '配置通知目标' })
  await creator.getByRole('button', { name: '取消' }).click()
  await expect(add).toBeEnabled()
  await expect(save).toBeHidden()

  await add.click()
  await creator.getByLabel('目标名称').fill('phone')
  await form.getByLabel('主题').fill('updates')
  await expect(mode).toBeHidden()
  await expect(add).toBeHidden()
  await expect(save).toBeHidden()
  await creator.getByRole('button', { name: '创建' }).click()
  await expect(form.getByRole('group', { name: 'phone' })).toBeVisible()
  await expect(add).toBeEnabled()

  await add.click()
  await expect(add).toBeHidden()
  await expect(creator.getByLabel('目标名称')).toBeVisible()
  await expect(form.getByRole('group', { name: 'phone' })).toBeVisible()
  await creator.getByRole('button', { name: '取消' }).click()
  await expect(add).toBeFocused()
  await expect(add).toBeEnabled()
  await expect(form.getByRole('group', { name: 'phone' })).toBeVisible()
  await expect(save).toBeHidden()
  await expect(mode).toBeHidden()
  await expect(form.getByLabel('目标名称')).toHaveCount(0)
})

test('edits routing and credentials with HTTP authentication off', async ({
  page,
}) => {
  let settings: NotificationSettings = {
    mode: 'all',
    always: [],
    order: ['team', 'backup', 'ops'],
    destinations: [
      {
        id: 'ops',
        kind: 'ntfy',
        endpoint: '',
        target: 'ops-topic',
        sender: '',
        credential_set: true,
      },
      {
        id: 'team',
        kind: 'slack',
        endpoint: '',
        target: '',
        sender: '',
        credential_set: true,
      },
      {
        id: 'backup',
        kind: 'webhook',
        endpoint: 'https://example.test/backup',
        target: '',
        sender: '',
        credential_set: false,
      },
    ],
  }
  const updates: NotificationSettingsUpdate[] = []
  await page.route('**/api/config', (route) =>
    route.fulfill({
      json: {
        revision: 1,
        fields: [{ path: '/http/auth/type', value: 'none', locked: false }],
        sources: [],
        warnings: [],
      },
    }),
  )
  await page.route('**/api/notifications/settings', (route) => {
    if (route.request().method() === 'PUT') {
      const update = route.request().postDataJSON() as NotificationSettingsUpdate
      updates.push(update)
      const previous = settings.destinations
      settings = {
        ...update,
        destinations: update.destinations.map(({ credential, ...item }) => ({
          ...item,
          credential_set:
            credential === undefined
              ? (previous.find((value) => value.id === item.id)?.credential_set ??
                false)
              : credential !== '',
        })),
      }
    }
    return route.fulfill({ json: settings })
  })

  await page.goto('/config')
  await expect(page).toHaveURL('/config/resolver')
  const notifications = page.getByRole('tab', { name: '通知' })
  await notifications.click()
  await expect(page).toHaveURL('/config/notification')
  await page.reload()
  await expect(notifications).toHaveAttribute('aria-selected', 'true')
  await expect(page.getByRole('link', { name: '通知设置' })).toHaveCount(0)
  await expect(page.getByRole('navigation', { name: '面包屑' })).toHaveCount(0)
  await expect(page.getByRole('tabpanel', { name: '通知' })).toBeVisible()
  const team = page.getByRole('group', { name: 'team', exact: true })
  const ops = page.getByRole('group', { name: 'ops', exact: true })
  const webhook = team.getByLabel('Slack Webhook 地址')
  const token = ops.getByLabel('访问令牌')
  const save = page.getByRole('button', { name: '保存通知设置' })
  const status = page.getByRole('form', { name: '通知设置' }).getByRole('status')

  await expect(webhook).toHaveAttribute('type', 'password')
  await expect(webhook).toHaveValue('')
  await page.getByLabel('发送模式').selectOption('fallback')
  await page.getByRole('tab', { name: '解析器' }).click()
  await expect(page).toHaveURL('/config/resolver')
  await expect(save).toBeHidden()
  await page.goBack()
  await expect(page).toHaveURL('/config/notification')
  await expect(page.getByLabel('发送模式')).toHaveValue('fallback')
  await page.goForward()
  await expect(page).toHaveURL('/config/resolver')
  await expect(save).toBeHidden()
  await notifications.click()
  await expect(page.getByLabel('发送模式')).toHaveValue('fallback')
  await ops.getByRole('checkbox', { name: '始终发送' }).check()
  await team.getByRole('button', { name: '下移：team' }).press('Enter')
  await save.click()
  await expect(status).toHaveText('通知设置已保存')
  expect(updates[0]).toMatchObject({
    mode: 'fallback',
    always: ['ops'],
    order: ['backup', 'team'],
  })
  for (const destination of updates[0].destinations) {
    expect(destination).not.toHaveProperty('credential')
    expect(destination).not.toHaveProperty('credential_set')
  }

  await ops.getByLabel('主题').fill('new-topic')
  await save.click()
  await expect(token).toBeFocused()
  expect(updates).toHaveLength(1)

  await ops.getByRole('checkbox', { name: '保存时清除凭据' }).check()
  await expect(token).toBeDisabled()
  await webhook.fill('https://example.test/new-webhook-token')
  await save.click()
  await expect(status).toHaveText('通知设置已保存')
  expect(updates[1].destinations).toEqual(
    expect.arrayContaining([
      expect.objectContaining({ id: 'ops', target: 'new-topic', credential: '' }),
      expect.objectContaining({
        id: 'team',
        credential: 'https://example.test/new-webhook-token',
      }),
    ]),
  )
  await expect(webhook).toHaveValue('')
})
