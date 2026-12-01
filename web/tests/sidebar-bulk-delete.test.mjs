import assert from 'node:assert/strict'
import test from 'node:test'
import { includesTeamLeader } from '../src/thread-selection.ts'

const teams = ['thread', 'terminal', 'codex', 'agy'].map((leaderKind) => ({
  leaderKind, leaderId: `${leaderKind}-leader`, children: [{ taskId: `${leaderKind}-child` }],
}))

test('selecting a current leader of any kind shows the team deletion note', () => {
  for (const { leaderId } of teams) {
    assert.equal(includesTeamLeader(['ordinary', leaderId], teams), true, leaderId)
  }
})

test('selecting children or ordinary tasks does not show the note', () => {
  assert.equal(includesTeamLeader(['ordinary', 'codex-child'], teams), false)
  assert.equal(includesTeamLeader([], teams), false)
  assert.equal(includesTeamLeader(['codex-leader'], []), false)
})
