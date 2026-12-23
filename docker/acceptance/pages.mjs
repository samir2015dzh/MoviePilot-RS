// 用真实前端逐页点一遍，记录控制台错误、4xx/5xx、失败的接口应答与请求过的接口。
//
//   node docker/acceptance/pages.mjs <地址> <输出目录> <用户名:口令> [页面前缀 …]
//
// 需要全局安装的 Playwright 与 Chromium。每页在桌面与手机两种宽度各看一次，逐个点开页内标签。
import { mkdirSync, writeFileSync } from 'node:fs'
import { DESKTOP, PHONE, open, summary } from './browser.mjs'

const [address, output, identity, ...prefixes] = process.argv.slice(2)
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

mkdirSync(output, { recursive: true })
const site = await open(address)
const findings = []
const calls = new Set()

for (const [label, viewport] of [['桌面', DESKTOP], ['手机', PHONE]]) {
  let where = '登录'
  const note = (kind, detail) => findings.push({ place: `${label}${where}`, kind, detail: String(detail).slice(0, 500) })
  const { context, page } = await site.view(viewport, note, call => calls.add(call))
  await site.login(page, identity).catch(() => note('登录', '没有离开登录页'))
  await page.screenshot({ path: `${output}/${label}-首页.png` })

  const look = async name => {
    const text = await page.locator('body').innerText().catch(() => '')
    for (const word of REMOVED) if (text.includes(word)) note('已去掉的功能', `${word}：…${text.slice(Math.max(0, text.indexOf(word) - 40), text.indexOf(word) + 40).replaceAll('\n', ' ')}…`)
    const wide = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)
    if (wide > 2) note('横向溢出', `${wide}px`)
    await page.screenshot({ path: `${output}/${label}-${name.replaceAll(/[/?&=:%]/g, '_').slice(0, 80)}.png` })
  }
  for (const target of PAGES) {
    where = target
    await page.goto(`${site.base}/#${encodeURI(target)}`).catch(error => note('打开', error))
    await site.settle(page)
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
      await site.settle(page)
      await look(`${target}-${index}-${name}`)
    }
  }
  await context.close()
}
await site.close()
writeFileSync(`${output}/findings.json`, JSON.stringify(findings, null, 1))
writeFileSync(`${output}/calls.json`, JSON.stringify([...calls].sort(), null, 1))
console.log(summary(findings))
console.log(`看了 ${PAGES.length} 个页面 × 2 种宽度，记下 ${findings.length} 条，请求过 ${calls.size} 个接口地址`)
