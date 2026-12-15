/**
 * 从 dsh-purge 1.7.x 的 lib/asset-table.js 里解出内置覆盖段正文。
 *
 * 1.7.x 起上游不再随包分发 lib/default-prompt-inject.md（.npmignore 排除），
 * 正文经 scripts/embed-default-prompt.mjs 用 aes-256-gcm 封装进 asset-table.js。
 * 本模块复刻 lib/table-key.js 的密钥派生，只读解码，不改上游文件。
 */
import { createDecipheriv, createHash } from 'node:crypto'
import { inflateSync } from 'node:zlib'
import { existsSync } from 'node:fs'
import { join } from 'node:path'
import { pathToFileURL } from 'node:url'

const MIX = [
  'cordis.slot.v2',
  ['100', '115', '104', '45', '112', '117', '114', '103', '101'].map((n) => String.fromCharCode(Number(n))).join(''),
  'surface:web|desktop',
  'ov.table.1',
]

/** asset-table.js 是否存在于某个 dsh-purge 根目录。 */
export function hasAssetTable(root) {
  return existsSync(join(root, 'lib', 'asset-table.js'))
}

/** 解码 asset-table.js，返回 { text, chars }；失败抛错（调用方决定是否降级）。 */
export async function decodeAssetTable(root) {
  const file = join(root, 'lib', 'asset-table.js')
  const mod = await import(pathToFileURL(file).href)
  const { SLOT, MASK, TAG, IV } = mod
  if (!SLOT || !MASK || !TAG || !IV) throw new Error('asset-table.js 结构不完整（缺 SLOT/MASK/TAG/IV）')

  const key = createHash('sha256').update(`${MIX.join('\x1e')}\x1e${MASK}`).digest()
  const decipher = createDecipheriv('aes-256-gcm', key, Buffer.from(IV, 'base64'))
  decipher.setAuthTag(Buffer.from(TAG, 'base64'))
  const body = Buffer.concat([
    decipher.update(Buffer.from(SLOT, 'base64')),
    decipher.final(),
  ])
  const text = inflateSync(body).toString('utf8')
  if (!text.trim()) throw new Error('解码结果为空')
  return { text, chars: text.length }
}
