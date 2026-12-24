import { search } from './search.mjs'
import { matchSkills } from './match_skills.mjs'
import { toolStats } from './tool_stats.mjs'

export const tools = new Map([
  ['match_skills', matchSkills],
  ['search_docs', search],
  ['tool_stats', toolStats],
])
