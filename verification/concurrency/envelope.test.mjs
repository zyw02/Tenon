import { strict as assert } from 'node:assert'
import { createRequire } from 'node:module'
import { test } from 'node:test'
import { readFileSync } from 'node:fs'
const Ajv = createRequire(import.meta.url)('ajv/dist/2020').default
const load = name => JSON.parse(readFileSync(new URL('../../docs/ctx-sdk/'+name, import.meta.url)))
const valid = new Ajv({strict:true}).compile(load('envelope.schema.json'))
const cases = load('examples/envelopes.json')
test('published envelopes use the same schema as the SDK examples', () => {
  for (const e of cases) assert.ok(valid(e), JSON.stringify(valid.errors))
})
test('a request grants no authority and error status cannot carry a result', () => {
  const [req, ok, error] = cases
  for (const e of [{...req, permit:true}, {...req, sessionId:'unexpected'}, {...req, method:''},
    {...req, protocolVersion:'0.2'}, {...ok, error:error.error}, {...error,payload:null},
    {...error,error:{...error.error,started:undefined}}]) assert.equal(valid(e),false)
})
test('version components and optional fields match the Rust decoder', () => {
  const [req] = cases
  for (const version of ['0.0','1.9999','65535.65535']) assert.equal(valid({...req,version}),true)
  for (const version of ['1.65536','65536.1','01.0']) assert.equal(valid({...req,version}),false)
  for (const field of ['name','deadline','parentRequestId']) assert.equal(valid({...req,[field]:null}),false)
})
