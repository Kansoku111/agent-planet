// Which team and side chat an opened task belongs to (web/src/team-side-chat.ts).
import assert from 'node:assert/strict'
import test from 'node:test'
import { sideChatForThread, teamForTask } from '../src/team-side-chat.ts'

const team = {
  id: 'team-1', workspace: 'C:/work/team', leaderId: 'leader',
  children: [{ taskId: 'child-1' }, { taskId: 'child-2' }],
}
const thread = (patch = {}) => ({ id: 'thread-1', workspace: 'C:/work/thread', ...patch })

test('a team is found from its leader and from each of its children, and from no other task', () => {
  const teams = [team]
  assert.equal(teamForTask(teams, 'leader')?.id, 'team-1')
  assert.equal(teamForTask(teams, 'child-1')?.id, 'team-1')
  assert.equal(teamForTask(teams, 'child-2')?.id, 'team-1')
  assert.equal(teamForTask(teams, 'someone-else'), undefined)
  assert.equal(teamForTask(undefined, 'leader'), undefined)
})

test('team leaders and children share the team side chat, ordinary tasks keep their own, delegated tasks have none', () => {
  assert.deepEqual(sideChatForThread(thread({ team: { id: 'team-1', role: 'leader' } }), team), { kind: 'team', id: 'team-1', workspace: 'C:/work/team' })
  assert.deepEqual(sideChatForThread(thread({ team: { id: 'team-1', role: 'member' } }), team), { kind: 'team', id: 'team-1', workspace: 'C:/work/team' })
  assert.deepEqual(sideChatForThread(thread(), undefined), { kind: 'thread', id: 'thread-1', workspace: 'C:/work/thread' })
  assert.equal(sideChatForThread(thread({ ab: true }), undefined), null)
  assert.equal(sideChatForThread(thread({ preset: 'run-1' }), undefined), null)
  // A stale team mark with no team record left gets no team chat, and no task chat either.
  assert.equal(sideChatForThread(thread({ team: { id: 'gone', role: 'leader' } }), undefined), null)
})
