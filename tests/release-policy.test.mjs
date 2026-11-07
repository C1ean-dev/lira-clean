import test from 'node:test'
import assert from 'node:assert/strict'
import { nextVersion, gate, integrate } from '../scripts/release-policy.mjs'

function fixture(reviews, permission = 'write') {
  const pull = { number: 7, base: { ref: 'main', sha: 'base' }, head: { sha: 'head', repo: { full_name: 'C1ean-dev/lira-clean' } }, user: { login: 'author' }, state: 'open', draft: false, merged: false, merge_commit_sha: 'candidate' }
  let merged = false
  const github = { rest: { git: { getCommit: async () => ({ data: { parents: [{ sha: 'head' }, { sha: 'base' }], tree: { sha: 'tree' } } }) }, pulls: { get: async () => ({ data: pull }), listReviews() {}, merge: async () => { merged = true; return { data: { merged: true, sha: 'merged' } } } }, repos: { getCollaboratorPermissionLevel: async () => ({ data: { permission } }) } }, paginate: async () => reviews }
  const outputs = {}
  const args = { github, context: { repo: { owner: 'C1ean-dev', repo: 'lira-clean' }, payload: { pull_request: { number: 7 } } }, core: { setOutput: (key, value) => { outputs[key] = value }, info() {} } }
  return { args, pull, outputs, merged: () => merged }
}
const approve = (commit_id = 'head') => ({ user: { login: 'reviewer' }, state: 'APPROVED', commit_id })

test('a maintainer approval starts tests for the merge candidate, not publication immediately', async () => {
  const f = fixture([approve()]); await gate(f.args)
  assert.equal(f.outputs.run, 'true'); assert.equal(f.outputs.test_sha, 'candidate'); assert.equal(f.merged(), false)
  assert.equal(await integrate({ ...f.args, number: 7, head: 'head', base: 'base', test_sha: 'candidate' }), 'merged')
})
test('old, dismissed, read-only or superseded approvals cannot ship a release', async () => {
  for (const reviews of [[], [approve('old')], [approve(), { user: { login: 'reviewer' }, state: 'DISMISSED' }], [approve(), { user: { login: 'reviewer' }, state: 'CHANGES_REQUESTED' }]]) {
    const f = fixture(reviews); await gate(f.args); assert.equal(f.outputs.run, 'false')
  }
  const f = fixture([approve()], 'read'); await gate(f.args); assert.equal(f.outputs.run, 'false')
})
test('a different head or base after testing blocks automatic integration', async () => {
  const f = fixture([approve()])
  await assert.rejects(integrate({ ...f.args, number: 7, head: 'old', base: 'base' }))
  await assert.rejects(integrate({ ...f.args, number: 7, head: 'head', base: 'old' }))
  assert.equal(f.merged(), false)
})

test('a human maintainer can approve their own PR by explicitly merging it', async () => {
  const f = fixture([])
  Object.assign(f.pull, { merged: true, state: 'closed', merged_by: { login: 'author', type: 'User' } })
  await gate(f.args)
  assert.equal(f.outputs.run, 'true')
  assert.equal(f.outputs.test_sha, f.pull.merge_commit_sha)
  assert.equal(await integrate({ ...f.args, number: 7, head: 'head', base: 'base', test_sha: f.outputs.test_sha }), f.pull.merge_commit_sha)
  assert.equal(f.merged(), false)
})

test('an unreviewed bot merge or a merger without write permission does not approve a release', async () => {
  for (const [type, permission] of [['Bot', 'write'], ['User', 'read']]) {
    const f = fixture([], permission)
    Object.assign(f.pull, { merged: true, state: 'closed', merged_by: { login: 'merger', type } })
    await gate(f.args)
    assert.equal(f.outputs.run, 'false')
  }
})
test('stable releases advance monotonically and ignore draft and preview tags', () => {
  assert.equal(nextVersion([{ tag_name: 'v0.1.0-native.2', prerelease: true }]), '0.1.1')
  assert.equal(nextVersion([{ tag_name: 'v0.1.8' }, { tag_name: 'v9.0.0', draft: true }]), '0.1.9')
  assert.equal(nextVersion([{ tag_name: 'v0.1.8' }], '0.2.0'), '0.2.0')
})

test('an outdated merge candidate or different integrated tree cannot be published', async () => {
  const f = fixture([approve()])
  f.args.github.rest.git.getCommit = async () => ({ data: { parents: [{ sha: 'old' }], tree: { sha: 'tree' } } })
  await assert.rejects(gate(f.args), /head e a base/)
  f.args.github.rest.git.getCommit = async ({ commit_sha }) => ({ data: { tree: { sha: commit_sha } } })
  await assert.rejects(integrate({ ...f.args, number: 7, head: 'head', base: 'base', test_sha: 'candidate' }), /diverge/)
})
