// 用真实前端做主要操作：点按钮、填表单、保存，再重新打开看还在不在。
//
//   node docker/acceptance/operate.mjs <地址> <输出目录> <用户名:口令> [--initialize | --plugins] [只做名字里含这段文字的操作]
//
// 假定主流程跑过（第 1 集与电影在库里，站点上有第 2 集）；会改数据，用一次性环境。`--initialize` 改为在全新的环境里
// 经页面建立管理员并登录；`--plugins` 改为看已经启用的插件的数据页、
// 仪表盘挂件与设置弹窗。
import { mkdirSync } from 'node:fs'
import { DESKTOP, open, summary } from './browser.mjs'

const [address, output, identity, ...rest] = process.argv.slice(2)
const option = rest.find(part => part.startsWith('--'))
const only = rest.find(part => !part.startsWith('--'))
const [username, password] = identity.split(':')
mkdirSync(output, { recursive: true })
const site = await open(address)
const findings = []
let where = '登录'
const note = (kind, detail) => findings.push({ place: where, kind, detail: String(detail).slice(0, 500) })
const { page } = await site.view(DESKTOP, note)
page.setDefaultTimeout(10000)
let failed = 0

const settle = () => site.settle(page)
const dialog = () => page.locator('.v-overlay--active').last()
const button = name => page.getByRole('button', { name, exact: true })
const field = (label, scope = page) => scope.locator('.v-input').filter({ has: page.locator('label', { hasText: label }) }).locator('input, textarea').first()

/** 完整重新打开一页，不沿用前端内存里的内容。 */
async function go(target) {
  await page.goto('about:blank')
  await page.goto(`${site.base}/#${encodeURI(target)}`)
  await settle()
}

/** 直接问接口，与页面看到的对照。 */
async function api(path) {
  const form = new URLSearchParams({ username, password })
  const { access_token: token } = await (await fetch(`${site.base}/api/v1/login/access-token`, { method: 'POST', body: form })).json()
  const body = await (await fetch(`${site.base}/api/v1${path}`, { headers: { Authorization: `Bearer ${token}` } })).json()
  return body?.data ?? body
}

function equal(what, expected, actual) {
  if (expected && typeof expected === 'object') {
    const keys = [...new Set([...Object.keys(expected), ...Object.keys(actual ?? {})])]
    // 下划线开头的是界面自己的状态（停在哪个标签页）
    for (const key of keys.filter(key => !key.startsWith('_'))) equal(`${what} ${key}`, expected[key], actual?.[key])
  } else if (expected !== actual) throw new Error(`${what}：应为 ${JSON.stringify(expected)}，实为 ${JSON.stringify(actual)}`)
}

async function until(what, found, seconds = 30) {
  for (const end = Date.now() + seconds * 1000; Date.now() < end; await page.waitForTimeout(500)) {
    const result = await found()
    if (result) return result
  }
  throw new Error(`等待超时：${what}`)
}

/** 名字里没有指定的文字时跳过。 */
async function step(name, work) {
  if (only && !name.includes(only)) return
  where = name
  try {
    await work()
    console.log(`通过  ${name}`)
  } catch (error) {
    failed++
    console.log(`不符  ${name}：${String(error.message).split('\n')[0]}`)
  }
  await page.screenshot({ path: `${output}/操作-${name.replaceAll('/', '_')}.png` })
}

if (option === '--initialize') {
  await step('首次打开跳到初始化页，建立管理员后登录', async () => {
    await page.goto(site.base)
    await page.waitForURL(url => url.hash.includes('initialize'), { timeout: 15000 })
    const inputs = page.locator('input:visible')
    await inputs.first().fill(username)
    const secrets = page.locator('input[type=password]:visible')
    await secrets.nth(0).fill(password)
    await secrets.nth(1).fill(password)
    await page.locator('button[type=submit]').click()
    await until('离开初始化页', () => !page.url().includes('initialize'))
    if (page.url().includes('login')) await site.login(page, identity)
    equal('登录的用户', username, (await api('/user/current')).name)
  })
} else if (option === '--plugins') {
  await site.login(page, identity)
  const installed = await api('/plugin/')
  const card = name => page.locator('.plugin-card').filter({ has: page.locator('.plugin-card__name', { hasText: name }) }).first()
  const text = async () => (await page.locator('.v-overlay--active').allInnerTexts()).join('\n')

  await step('仪表盘上的插件挂件', async () => {
    const metas = await api('/plugin/dashboard/meta')
    await go('/dashboard')
    // 挂件默认不显示，在仪表盘设置里打开
    await page.locator('.v-fab button:visible, button.v-fab:visible').last().click()
    await settle()
    await page.locator('.compact-fab-stack button').first().click()
    await settle()
    for (const { name } of metas) {
      const choice = dialog().getByText(name, { exact: true }).first()
      await choice.scrollIntoViewIfNeeded()
      await choice.click()
    }
    await dialog().getByRole('button', { name: '保存', exact: true }).click()
    await settle()
    await go('/dashboard')
    console.log(`      挂件：${metas.map(item => item.name).join('、')}`)
    const shown = await page.locator('main, .layout-page-content').first().innerText()
    for (const { name } of metas) if (!shown.includes(name)) throw new Error(`没有显示 ${name}`)
    await page.setViewportSize({ width: 1440, height: 2600 })
  })
  await page.setViewportSize(DESKTOP)
  for (const { id, plugin_name: name, has_page: paged } of installed) {
    if (paged)
      await step(`${name}：数据页`, async () => {
        await go('/plugins')
        await card(name).click()
        await settle()
        const shown = (await text()).replace(name, '').trim()
        if (shown.length < 8) throw new Error(`数据页没有内容：${shown}`)
      })
    await step(`${name}：打开设置，保存后不变`, async () => {
      const before = await api(`/plugin/${id}`)
      await go('/plugins')
      await card(name).locator('button').last().click()
      await settle()
      await dialog().getByText('设置', { exact: true }).click()
      await settle()
      await dialog().getByRole('button', { name: '保存', exact: true }).click()
      await settle()
      equal('设置', before, await api(`/plugin/${id}`))
      await until('保存后运行', async () => (await api('/plugin/')).find(item => item.id === id).state)
    })
  }
} else {
  await site.login(page, identity)

  await step('系统设置：改访问域名，保存后重开仍在', async () => {
    await go('/setting?tab=system')
    await field('访问域名').fill('http://moviepilot.acceptance.test')
    await button('保存').first().click()
    await settle()
    await go('/setting?tab=system')
    equal('访问域名', 'http://moviepilot.acceptance.test', await field('访问域名').inputValue())
  })
  await step('高级设置：开图片缓存，保存后重开仍在', async () => {
    await button('高级设置').click()
    await settle()
    const before = await field('全局图片缓存', dialog()).isChecked()
    await field('全局图片缓存', dialog()).click()
    await dialog().getByRole('button', { name: '保存', exact: true }).click()
    await settle()
    await go('/setting?tab=system')
    await button('高级设置').click()
    await settle()
    equal('全局图片缓存', !before, await field('全局图片缓存', dialog()).isChecked())
  })
  await step('下载器：在弹窗里改设置，保存后重开仍在，口令不丢', async () => {
    await go('/setting?tab=system')
    await page.getByText('qb', { exact: true }).first().click()
    await settle()
    const before = await field('顺序下载', dialog()).isChecked()
    await field('顺序下载', dialog()).click()
    await dialog().getByRole('button', { name: '保存', exact: true }).click()
    await settle()
    await button('保存').nth(1).click()
    await settle()
    await go('/setting?tab=system')
    await page.getByText('qb', { exact: true }).first().click()
    await settle()
    equal('顺序下载', !before, await field('顺序下载', dialog()).isChecked())
    equal('下载器还能连上', true, (await api('/system/moduletest/QbittorrentModule'))?.success ?? true)
  })
  await step('站点：编辑超时时间，保存后重开仍在，Cookie 不变', async () => {
    const edit = async () => {
      await go('/site')
      const card = page.locator('.site-card').filter({ hasText: '甲站' }).first()
      await card.hover()
      await card.getByLabel('更多').click()
      await settle()
      await dialog().getByText('编辑站点').first().click()
      await settle()
    }
    const before = (await api('/site/')).find(item => item.name === '甲站')
    await edit()
    await field('超时时间', dialog()).fill('37')
    await dialog().getByRole('button', { name: '保存', exact: true }).click()
    await settle()
    await edit()
    equal('超时时间', '37', await field('超时时间', dialog()).inputValue())
    const after = (await api('/site/')).find(item => item.name === '甲站')
    equal('其余设置', { ...before, timeout: 37, lst_mod_date: null }, { ...after, lst_mod_date: null })
  })
  await step('资源搜索：点结果、确认下载，下载管理里能看到', async () => {
    await go('/resource?keyword=长夜列车&sites=1,2')
    await page.getByText('Night.Train.S01E02.2023.1080p.WEB-DL.H264-GRP1').first().click()
    await settle()
    await dialog().getByRole('button', { name: '开始下载' }).click()
    await until('下载任务', async () => (await api('/download/')).some(item => JSON.stringify(item).includes('S01E02')))
    await go('/downloading')
    await until('页面上的任务', async () => (await page.locator('body').innerText()).includes('长夜列车'))
  })
  await step('媒体详情：选季订阅，订阅页能看到', async () => {
    await go('/media?media_source=themoviedb&media_id=203&title=星港日志&year=2026&type=电视剧')
    await button('订阅').last().click()
    await settle()
    await dialog().locator('input[type=checkbox]').first().click()
    await settle()
    await dialog().locator('button').last().click()
    await until('订阅', async () => (await api('/subscribe/')).some(item => item.name === '星港日志'))
    await go('/subscribe/tv')
    await page.getByText('星港日志').first().waitFor({ timeout: 10000 })
  })
  await step('订阅：改关键词，保存后重开仍在，再取消订阅', async () => {
    const card = () => page.getByText('星港日志').first()
    await card().click()
    await settle()
    await field('搜索关键词', dialog()).fill('Harbor Log')
    await dialog().getByRole('button', { name: '保存', exact: true }).click()
    await settle()
    await go('/subscribe/tv')
    await card().click()
    await settle()
    equal('搜索关键词', 'Harbor Log', await field('搜索关键词', dialog()).inputValue())
    await dialog().getByRole('button', { name: '取消订阅' }).click()
    await settle()
    const confirm = page.locator('.v-overlay--active').getByRole('button', { name: /^(确认|确定)$/ })
    if (await confirm.count()) await confirm.last().click()
    await until('取消订阅', async () => !(await api('/subscribe/')).some(item => item.name === '星港日志'))
  })
  await step('插件：启用、改设置，保存后重开仍在', async () => {
    const card = () => page.locator('.v-card').filter({ hasText: '共享识别词' }).last()
    const state = async () => (await api('/plugin/')).find(item => item.id === 'RemoteIdentifiers').state
    await go('/plugins')
    // 没启用过的插件只有“启用”按钮，启用后直接打开设置
    await card().getByRole('button', { name: '启用', exact: true }).click()
    await dialog().locator('textarea:visible').first().waitFor()
    await dialog().locator('textarea:visible').first().fill('https://hook.acceptance.test/words.txt')
    await field('启用插件', dialog()).setChecked(true)
    await dialog().getByRole('button', { name: '保存', exact: true }).click()
    await until('插件运行', state)
    await go('/plugins')
    await card().locator('button').last().click()
    await settle()
    await dialog().getByText('设置', { exact: true }).click()
    await settle()
    equal('地址', 'https://hook.acceptance.test/words.txt', await dialog().locator('textarea:visible').first().inputValue())
  })
  await step('用户：添加普通用户并能登录', async () => {
    await go('/user')
    const buttons = page.locator('button:visible')
    await buttons.nth((await buttons.count()) - 1).click()
    await settle()
    await field('用户名', dialog()).fill('operator')
    await field('密码', dialog()).fill('Us3r-test-pass')
    await field('确认密码', dialog()).fill('Us3r-test-pass')
    await dialog().getByRole('button', { name: '添加', exact: true }).last().click()
    await until('新用户', async () => (await api('/user/')).some(item => item.name === 'operator'))
    const reply = await fetch(`${site.base}/api/v1/login/access-token`, { method: 'POST', body: new URLSearchParams({ username: 'operator', password: 'Us3r-test-pass' }) })
    equal('新用户登录', 200, reply.status)
  })
  await step('个人资料：改昵称，保存后重开仍在', async () => {
    await go('/profile')
    await field('昵称').fill('验收员')
    await button('保存').click()
    await settle()
    await go('/profile')
    equal('昵称', '验收员', await field('昵称').inputValue())
  })
  await step('整理历史：手动整理的预览有结果', async () => {
    await go('/history')
    await page.getByLabel('远山灯火 的操作').first().click()
    await settle()
    await dialog().getByText('重新整理').first().click()
    await settle()
    await dialog().getByRole('button', { name: '预览' }).first().click()
    await until('预览', async () => (await page.locator('.v-overlay--active').allInnerTexts()).join().includes('远山灯火 (2022)'))
  })
  await step('整理历史：删除一条记录，不动文件', async () => {
    await go('/history')
    const before = (await api('/history/transfer?page=1&count=50')).total
    await page.getByLabel('远山灯火 的操作').first().click()
    await settle()
    await dialog().getByText('删除', { exact: true }).first().click()
    await settle()
    await dialog().getByText(/仅.*记录/).first().click()
    await until('记录减少', async () => (await api('/history/transfer?page=1&count=50')).total === before - 1)
  })
  await step('捷径：名称识别与实时日志', async () => {
    const shortcuts = async name => {
      await go('/dashboard')
      await page.locator('header button, .layout-navbar button').nth(1).click()
      await settle()
      await dialog().getByText(name, { exact: true }).first().click()
      await settle()
    }
    await shortcuts('名称识别测试')
    await dialog().locator('textarea:visible').first().fill('Night.Train.S01E02.2023.1080p.WEB-DL.H264-GRP1')
    await dialog().getByRole('button', { name: '识别', exact: true }).click()
    await until('识别结果', async () => (await page.locator('.v-overlay--active').allInnerTexts()).join().includes('长夜列车'))
    await shortcuts('实时日志')
    await until('日志内容', async () => /INFO|WARNING/.test((await page.locator('.v-overlay--active').allInnerTexts()).join()))
  })
  await step('全局搜索：输入片名，找到媒体', async () => {
    await go('/dashboard')
    await page.keyboard.press('Control+K')
    await page.waitForTimeout(500)
    await page.keyboard.type('长夜列车')
    await page.keyboard.press('Enter')
    await until('搜索结果页', async () => page.url().includes('/browse/') && (await page.locator('main, .layout-page-content').innerText()).includes('长夜列车'))
  })
  await step('退出登录后回到登录页', async () => {
    await page.locator('.v-avatar:visible').first().click()
    await settle()
    await dialog().getByText('退出登录').click()
    await page.waitForURL(url => url.hash.startsWith('#/login'), { timeout: 15000 })
  })
}
await site.close()
console.log(summary(findings))
console.log(failed ? `没有通过：${failed} 项` : '全部通过')
process.exitCode = failed ? 1 : 0
