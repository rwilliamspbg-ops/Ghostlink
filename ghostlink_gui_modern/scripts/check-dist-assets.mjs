#!/usr/bin/env node
// Build guard: every asset index.html references (script src, link href) must
// exist in dist/. Catches the /env-config.js 404 (served as text/plain) and any
// other file a plugin/bundler step could silently drop from the build output.

import { existsSync, readFileSync, statSync } from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const rootDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const distDir = path.join(rootDir, 'dist')
const htmlPath = path.join(distDir, 'index.html')

const EXTERNAL_URL = /^(?:[a-z][a-z0-9+.-]*:|\/\/|#)/i

function attr(tag, name) {
  const match = new RegExp(`\\b${name}\\s*=\\s*(?:"([^"]*)"|'([^']*)'|([^\\s"'=<>]+))`, 'i').exec(tag)
  return match ? (match[1] ?? match[2] ?? match[3]) : undefined
}

function referencedAssets(html) {
  const assets = []
  const tagRe = /<(script|link)\b([^>]*)>/gi
  for (const match of html.matchAll(tagRe)) {
    const [, tag, attributes] = match
    const url = attr(attributes, tag === 'script' ? 'src' : 'href')
    if (!url || EXTERNAL_URL.test(url)) continue
    assets.push({ tag, url: url.split(/[?#]/)[0] })
  }
  return assets
}

function resolveInDist(url) {
  return path.resolve(distDir, url.replace(/^\/+/, ''))
}

if (!existsSync(htmlPath)) {
  console.error(`check-dist-assets: missing ${path.relative(rootDir, htmlPath)} — run the build first`)
  process.exit(1)
}

const assets = referencedAssets(readFileSync(htmlPath, 'utf8'))
const missing = assets.filter(({ url }) => {
  const file = resolveInDist(url)
  return !existsSync(file) || !statSync(file).isFile()
})

if (missing.length > 0) {
  console.error('check-dist-assets: dist is missing files referenced by index.html:')
  for (const { tag, url } of missing) {
    console.error(`  <${tag} ${tag === 'script' ? 'src' : 'href'}="${url}"> -> ${path.relative(distDir, resolveInDist(url))}`)
  }
  console.error('\nRun `npm run build` again. If this persists, the build is dropping an asset it should emit.')
  process.exit(1)
}

console.log(`check-dist-assets: OK — ${assets.length} referenced asset(s) present in dist`)