// 用真实前端逐页点一遍，记录控制台错误、4xx/5xx、失败的接口应答与请求过的接口。
//
//   node docker/acceptance/pages.mjs <地址> <输出目录> <身份> [页面前缀 …]
//
// 身份：用户名:口令。需要全局安装的 Playwright 与 Chromium。每页在桌面与手机两种宽度各看一次，逐个点开页内标签。
// 主容器在 --internal 网络里没有开放端口，所以在本机开一个转发：浏览器经 localhost 访问，与正式的 HTTPS 一样是安全上下文。
import { createRequire } from 'node:module'
import { mkdirSync, writeFileSync } from 'node:fs'
import net from 'node:net'

const require = createRequire(import.meta.url)
const { chromium } = require(process.env.PLAYWRIGHT || '/opt/node22/lib/node_modules/playwright')

const [address, output, identity, ...prefixes] = process.argv.slice(2)
const [username, password] = identity.split(':')
const media = '/media?media_source=themoviedb&media_id=202&title=长夜列车&year=2023&type=电视剧'
const PAGES = [
  '/dashboard', '/resource', '/resource?keyword=长夜列车&sites=1,2', '/subscribe/tv', '/subscribe/movie', '/downloading', '/history',
  '/site', '/user', '/profile', '/plugins', '/filemanager', '/apps', media,
  ...['system', 'directory', 'site', 'rule', 'search', 'subscribe', 'notification'].map(tab => `/setting?tab=${tab}`),
  '/browse/media/search?title=长夜列车', '/credits/tmdb/credits/202/电视剧?title=长夜列车',
  '/person?personid=9001&source=themoviedb', '/没有这个页面',
].filter(page => !prefixes.length || prefixes.some(prefix => page.startsWith(prefix)))
// 已经去掉的功能不应再出现在页面上
const REMOVED = ['插件市场', 'Plex', 'Jellyfin', 'GitHub 授权', '工作流', '智能助手', 'AI 助手', 'Transmission', 'Rclone', 'Alist', 'Trimemedia', '飞牛']

async function forward(target) {
  const [host, port] = target.split(':')
  const server = net.createServer(client => {
    const upstream = net.connect(Number(port || 3000), host)
    client.pipe(upstream).pipe(client)
    client.on('error', () => upstream.destroy())
    upstream.on('error', () => client.destroy())
  })
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve))
  return server
}

mkdirSync(output, { recursive: true })
const server = await forward(address)
const base = `http://localhost:${server.address().port}`
const browser = await chromium.launch({ args: ['--no-proxy-server'] })
const findings = []
const calls = new Set()

for (const [label, viewport, mobile] of [['桌面', { width: 1440, height: 900 }, false], ['手机', { width: 390, height: 844 }, true]]) {
  const context = await browser.newContext({ viewport, isMobile: mobile, hasTouch: mobile, locale: 'zh-CN', timezoneId: 'Asia/Shanghai' })
  let where = '登录'
  const note = (kind, detail) => findings.push({ label, where, kind, detail: String(detail).slice(0, 500) })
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
    if (url.pathname.startsWith('/api')) calls.add(`${response.request().method()} ${url.pathname}`)
    if (response.status() >= 400) {
      const body = await response.text().catch(() => '')
      return note(`HTTP ${response.status()}`, `${response.request().method()} ${decodeURIComponent(url.pathname + url.search)} ${body.slice(0, 200)}`)
    }
    if ((response.headers()['content-type'] || '').includes('json')) {
      const body = await response.json().catch(() => null)
      if (body?.success === false) note('接口失败', `${response.request().method()} ${decodeURIComponent(url.pathname + url.search)} ${body.message}`)
    }
  })
  await page.goto(`${base}/#/login`)
  await page.locator('input').first().fill(username)
  await page.locator('input[type=password]').fill(password)
  await page.locator('button[type=submit]').click()
  await page.waitForURL(url => !url.hash.startsWith('#/login'), { timeout: 30000 }).catch(() => note('登录', '没有离开登录页'))
  await page.waitForTimeout(2500)
  await page.screenshot({ path: `${output}/${label}-首页.png` })

  for (const target of PAGES) {
    where = target
    const settle = async () => {
      await page.waitForLoadState('networkidle', { timeout: 4000 }).catch(() => {})
      await page.waitForTimeout(700)
    }
    const look = async name => {
      const text = await page.locator('body').innerText().catch(() => '')
      for (const word of REMOVED) if (text.includes(word)) note('已去掉的功能', `${word}：…${text.slice(Math.max(0, text.indexOf(word) - 40), text.indexOf(word) + 40).replaceAll('\n', ' ')}…`)
      const wide = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)
      if (wide > 2) note('横向溢出', `${wide}px`)
      await page.screenshot({ path: `${output}/${label}-${name.replaceAll(/[/?&=:%]/g, '_').slice(0, 80)}.png` })
    }
    await page.goto(`${base}/#${encodeURI(target)}`).catch(error => note('打开', error))
    await settle()
    const landed = decodeURIComponent(new URL(page.url()).hash.slice(1).split('?')[0])
    if (landed !== target.split('?')[0]) note('跳转', `到了 ${landed}`)
    await look(target)
    const tabs = page.locator('.v-tab:visible')
    const count = await tabs.count()
    for (let index = 0; index < Math.min(count, 12); index++) {
      const tab = tabs.nth(index)
      const name = (await tab.innerText({ timeout: 2000 }).catch(() => '')).trim().replaceAll('\n', ' ')
      where = `${target} › ${name}`
      await tab.click({ timeout: 4000 }).catch(error => note('点标签', String(error).split('\n')[0]))
      await settle()
      await look(`${target}-${index}-${name}`)
    }
  }
  await context.close()
}
await browser.close()
server.close()
writeFileSync(`${output}/findings.json`, JSON.stringify(findings, null, 1))
writeFileSync(`${output}/calls.json`, JSON.stringify([...calls].sort(), null, 1))
const grouped = new Map()
for (const item of findings) {
  const key = `${item.kind}｜${item.detail}`
  grouped.set(key, [...(grouped.get(key) || []), `${item.label}${item.where}`])
}
for (const [key, places] of grouped) console.log(`${key}\n    ${places.length} 处：${[...new Set(places)].slice(0, 6).join('；')}`)
console.log(`看了 ${PAGES.length} 个页面 × 2 种宽度，记下 ${findings.length} 条，请求过 ${calls.size} 个接口地址`)
