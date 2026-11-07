export function nextVersion(releases, baseline = '0.1.0') {
  const parse = value => {
    const match = /^v?(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/.exec(value)
    return match ? match.slice(1).map(Number) : null
  }
  const compare = (a, b) => a[0] - b[0] || a[1] - b[1] || a[2] - b[2]
  const base = parse(baseline)
  if (!base) throw new Error('Versão base inválida.')
  const stable = releases.filter(release => !release.draft && !release.prerelease).map(release => parse(release.tag_name)).filter(Boolean).sort(compare).at(-1)
  let version
  if (!stable) { version = [...base]; version[2]++ }
  else if (compare(base, stable) > 0) version = base
  else { version = [...stable]; version[2]++ }
  if (version[2] > 65535) { version[1]++; version[2] = 0 }
  if (version.some(value => !Number.isSafeInteger(value) || value > 65535)) throw new Error('Versão excede o formato do instalador Windows.')
  return version.join('.')
}

export async function approvedPull(github, repo, number) {
  const { data: pull } = await github.rest.pulls.get({ ...repo, pull_number: number })
  if (pull.base.ref !== 'main' || pull.draft || (!pull.merged && pull.state !== 'open')) return null
  // A human maintainer's explicit merge is the approval path for solo owners,
  // who cannot review their own PR. Bot merges still require a valid review.
  if (pull.merged && pull.merged_by?.type === 'User') {
    const { data } = await github.rest.repos.getCollaboratorPermissionLevel({ ...repo, username: pull.merged_by.login })
    if (['write', 'maintain', 'admin'].includes(data.permission)) return pull
  }
  const reviews = await github.paginate(github.rest.pulls.listReviews, { ...repo, pull_number: number, per_page: 100 })
  const latest = new Map()
  for (const review of reviews) {
    if (review.user?.login && ['APPROVED', 'CHANGES_REQUESTED', 'DISMISSED'].includes(review.state)) latest.set(review.user.login, review)
  }
  let approved = false
  for (const [username, review] of latest) {
    if (username === pull.user.login) continue
    const { data } = await github.rest.repos.getCollaboratorPermissionLevel({ ...repo, username })
    if (!['write', 'maintain', 'admin'].includes(data.permission)) continue
    if (review.state === 'CHANGES_REQUESTED') return null
    if (review.state === 'APPROVED' && review.commit_id === pull.head.sha) approved = true
  }
  return approved ? pull : null
}

export async function gate({ github, context, core }) {
  const number = context.payload.pull_request?.number || Number(context.payload.inputs?.pull_request)
  if (!Number.isSafeInteger(number) || number < 1) throw new Error('Informe um PR válido.')
  const pull = await approvedPull(github, context.repo, number)
  const review = context.payload.review
  if (!pull || (review && (review.state.toLowerCase() !== 'approved' || review.commit_id !== pull.head.sha))) {
    core.setOutput('run', 'false'); core.info('Sem aprovação válida para o commit atual; nenhuma release será publicada.'); return
  }
  if (!pull.merged && pull.head.repo.full_name !== `${context.repo.owner}/${context.repo.repo}`) throw new Error('PRs de forks precisam ser integrados por um mantenedor antes da publicação.')
  if (!pull.merge_commit_sha) throw new Error('O GitHub ainda está calculando o merge. Execute novamente o workflow.')
  if (!pull.merged) {
    const { data: candidate } = await github.rest.git.getCommit({ ...context.repo, commit_sha: pull.merge_commit_sha })
    const parents = candidate.parents.map(parent => parent.sha)
    if (!parents.includes(pull.head.sha) || !parents.includes(pull.base.sha)) throw new Error('O candidato de merge ainda não inclui o head e a base atuais. Execute novamente o workflow.')
  }
  core.setOutput('run', 'true')
  core.setOutput('pr', String(number))
  core.setOutput('head', pull.head.sha)
  core.setOutput('base', pull.base.sha)
  core.setOutput('test_sha', pull.merge_commit_sha)
}

export async function integrate({ github, context, number, head, base, test_sha }) {
  const pull = await approvedPull(github, context.repo, Number(number))
  if (!pull || pull.head.sha !== head) throw new Error('O PR ou sua aprovação mudou depois dos testes. Nenhum merge foi realizado.')
  let sha = pull.merge_commit_sha
  if (!pull.merged) {
    if (pull.base.sha !== base) throw new Error('A main mudou durante os testes. Execute novamente o workflow para testar a nova base.')
    const { data } = await github.rest.pulls.merge({ ...context.repo, pull_number: Number(number), sha: head, merge_method: 'squash' })
    if (!data.merged) throw new Error('O GitHub não confirmou o merge.')
    sha = data.sha
  }
  const [tested, merged] = await Promise.all([test_sha, sha].map(commit_sha => github.rest.git.getCommit({ ...context.repo, commit_sha })))
  if (tested.data.tree.sha !== merged.data.tree.sha) throw new Error('O conteúdo integrado diverge dos testes. Execute novamente o workflow para validar o merge antes de publicar.')
  return sha
}
