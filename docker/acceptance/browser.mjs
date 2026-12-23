// 打开真实前端：本机转发、不出外网、记录控制台错误与接口应答。供 pages.mjs 与 operate.mjs 使用。
import { createRequire } from 'node:module'
import net from 'node:net'

const require = createRequire(import.meta.url)
const { chromium } = require(process.env.PLAYWRIGHT || '/opt/node22/lib/node_modules/playwright')

export const DESKTOP = { width: 1440, height: 900 }
export const PHONE = { width: 390, height: 844 }

/** 主容器在 --internal 网络里没有开放端口，在本机开一个转发：浏览器经 localhost 访问，与正式的 HTTPS 一样是安全上下文。 */
async function forward(address) {
  const [host, port] = address.split(':')
  const server = net.createServer(client => {
    const upstream = net.connect(Number(port || 3000), host)
    client.pipe(upstream).pipe(client)
    client.on('error', () => upstream.destroy())
    upstream.on('error', () => client.destroy())
  })
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve))
  return server
}

export async function open(address) {
  const server = await forward(address)
  const base = `http://localhost:${server.address().port}`
  const browser = await chromium.launch({ args: ['--no-proxy-server'] })

  /** 一个浏览器窗口；`note(种类, 内容)` 收到出现的问题，`called(方法 路径)` 收到请求过的接口。 */
  async function view(viewport, note, called = () => {}) {
    const mobile = viewport.width < 800
    const context = await browser.newContext({ viewport, isMobile: mobile, hasTouch: mobile, locale: 'zh-CN', timezoneId: 'Asia/Shanghai' })
    // 不让浏览器真的访问外网：海报由这里给一张色块，其余外部地址一律断开并记下来
    await context.route(url => url.origin !== base && url.protocol.startsWith('http'), route => {
      const url = new URL(route.request().url())
      if (url.hostname === 'image.tmdb.org')
        return route.fulfill({ contentType: 'image/svg+xml', body: '<svg xmlns="http://www.w3.org/2000/svg" width="300" height="450"><rect width="300" height="450" fill="#557"/></svg>' })
      note('外部地址', url.href)
      return route.abort()
    })
    const page = await context.newPage()
    page.on('console', message => message.type() === 'error' && note('控制台', message.text()))
    page.on('pageerror', error => note('脚本异常', error.stack || error))
    page.on('requestfailed', request => {
      const reason = request.failure()?.errorText
      if (reason !== 'net::ERR_ABORTED' && request.url().startsWith(base)) note('请求失败', `${request.method()} ${request.url()} ${reason}`)
    })
    page.on('response', async response => {
      const url = new URL(response.url())
      if (url.origin !== base) return
      const target = `${response.request().method()} ${decodeURIComponent(url.pathname + url.search)}`
      if (url.pathname.startsWith('/api')) called(`${response.request().method()} ${url.pathname}`)
      if (response.status() >= 400) {
        const body = await response.text().catch(() => '')
        return note(`HTTP ${response.status()}`, `${target} ${body.slice(0, 200)}`)
      }
      if ((response.headers()['content-type'] || '').includes('json')) {
        const body = await response.json().catch(() => null)
        if (body?.success === false) note('接口失败', `${target} ${body.message}`)
      }
    })
    return { context, page }
  }

  async function login(page, identity) {
    const [username, password] = identity.split(':')
    await page.goto(`${base}/#/login`)
    await page.locator('input').first().fill(username)
    await page.locator('input[type=password]').fill(password)
    await page.locator('button[type=submit]').click()
    await page.waitForURL(url => !url.hash.startsWith('#/login'), { timeout: 30000 })
    await page.waitForTimeout(2500)
  }

  async function settle(page) {
    await page.waitForLoadState('networkidle', { timeout: 4000 }).catch(() => {})
    await page.waitForTimeout(700)
  }

  async function close() {
    await browser.close()
    server.close()
  }

  return { base, view, login, settle, close }
}

/** 相同的问题合成一条，列出在哪些地方出现。 */
export function summary(findings) {
  const grouped = new Map()
  for (const { kind, detail, place } of findings) {
    const key = `${kind}｜${detail}`
    grouped.set(key, [...(grouped.get(key) || []), place])
  }
  return [...grouped].map(([key, places]) => `${key}\n    ${places.length} 处：${[...new Set(places)].slice(0, 6).join('；')}`).join('\n')
}
