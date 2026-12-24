// Real Cordis + DSH HMR on real Node file changes. No fake loader or cache.
import assert from 'node:assert/strict'
import { mkdtempSync, writeFileSync, rmSync, readFileSync } from 'node:fs'
import { join } from 'node:path'
import { tmpdir } from 'node:os'
import { pathToFileURL } from 'node:url'
import { setTimeout as delay } from 'node:timers/promises'
const folder = join(process.env.AIOS_DSH_ROOT, 'node_modules','@deepseek-ai')
const versions = {}
async function moduleOf(name) {
  versions[name] = JSON.parse(readFileSync(join(folder,name,'package.json'),'utf8')).version
  return import(pathToFileURL(join(folder,name,'lib/index.js')).href)
}
const { Context } = await moduleOf('cordis')
const { default: Loader } = await moduleOf('cordis-plugin-loader')
const { default: Timer } = await moduleOf('cordis-plugin-timer')
const { default: Hmr } = await moduleOf('dsh-hmr')
assert.equal(versions.cordis,'4.1.0')
assert.equal(versions['dsh-hmr'],'0.2.2-rc.5')
const root = mkdtempSync(join(tmpdir(),'dsh-file-changes-'))
const ctx = new Context()
ctx.baseUrl=pathToFileURL(root).href+'/'
const path = name=>join(root,name)
const put = (name, code)=>writeFileSync(path(name),code)
const firstPid=process.pid
async function until(test) {
  const end = performance.now()+4000
  while(!test()){
    if(performance.now()>end) throw new Error('timeout: '+test)
    await delay(2)
  }
}
const report={node:process.version,versions}
try {
  await ctx.plugin(Loader)
  await ctx.plugin(Timer)
  await ctx.plugin(Hmr,{root:['.'],ignored:[],debounce:15})
  assert.ok(ctx.hmr)
  let changes=0
  ctx.on('hmr/reload',()=>{changes++})
  put('value.mjs','export const value="v1"')
  put('branch.mjs','export {value} from "./value.mjs"')
  for (const name of ['left','right']) {
    put(name+'.mjs',`
      import {value} from './branch.mjs'
      export function apply(ctx) {
        let calls=0
        ctx.provide('${name}', {read:()=>[value,++calls]})
      }
    `)
  }
  put('fixed.mjs','export function apply(ctx){let i=0;ctx.provide("fixed",{read:()=>++i})}')
  const entries={}
  for (const name of ['left','right','fixed']) {
    const id=await ctx.loader.create({name:pathToFileURL(path(name+'.mjs')).href})
    entries[name]=ctx.loader.resolve(id)
  }
  await ctx.loader.await()
  const fixed=entries.fixed.fiber
  const left=entries.left.fiber
  const right=entries.right.fiber
  assert.deepEqual(ctx.get('left').read(),['v1',1])
  assert.deepEqual(ctx.get('right').read(),['v1',1])
  assert.equal(ctx.get('fixed').read(),1)
  assert.deepEqual(ctx.get('left').read(),['v1',2])
  await delay(180)
  const mark=performance.now()
  put('value.mjs','export const value="v2"')
  await until(()=>changes===1)
  await ctx.loader.await()
  report.fileChangeToEventMs=Number((performance.now()-mark).toFixed(3))
  assert.deepEqual(ctx.get('left').read(),['v2',1])
  assert.deepEqual(ctx.get('right').read(),['v2',1])
  assert.notEqual(entries.left.fiber,left)
  assert.notEqual(entries.right.fiber,right)
  assert.equal(entries.fixed.fiber,fixed)
  assert.equal(ctx.get('fixed').read(),2)
  Object.assign(report,{sharedDependencyReplacedBoth:true,unchangedServiceRetained:true,
                         privateCounterReset:true})
  await delay(180)
  put('value.mjs','globalThis.__aiosProbeRejected=true; throw new Error("intentional candidate import rejection"); export const value="broken"')
  // A successful subsequent change is a positive control on the same watcher.
  await until(()=>globalThis.__aiosProbeRejected===true)
  await delay(180)
  assert.deepEqual(ctx.get('left').read(),['v2',2])
  assert.deepEqual(ctx.get('right').read(),['v2',2])
  assert.equal(changes,1)
  put('value.mjs','export const value="v3"')
  await until(()=>changes===2)
  await ctx.loader.await()
  assert.deepEqual(ctx.get('left').read(),['v3',1])
  assert.equal(ctx.get('fixed').read(),3)
  assert.equal(process.pid,firstPid)
  Object.assign(report,{badImportObserved:true,badImportKeptPrevious:true,afterCorrection:"v3",sameProcess:true})
  console.log('RESULT '+JSON.stringify(report))
} finally {
  await ctx.fiber.dispose()
  rmSync(root,{recursive:true,force:true})
}
