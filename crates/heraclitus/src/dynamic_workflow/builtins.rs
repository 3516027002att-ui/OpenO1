//! Built-in dynamic workflow scripts available via `workflow({ name: ... })`.

pub const DEEP_RESEARCH_SCRIPT: &str = r#"export const meta = {
  name: 'deep-research',
  description: 'Scope -> pipeline(Search -> URL-dedup -> Fetch+Extract) -> 3-vote Verify -> Synthesize',
  whenToUse: 'Use for thorough multi-source web or document research with adversarial claim verification.',
  phases: [
    { title: 'Scope', detail: 'Split the research question into complementary search angles' },
    { title: 'Search', detail: 'Search and extract candidate claims per angle with URL deduplication' },
    { title: 'Verify', detail: '3-vote adversarial verification (2 refutations kill a claim)' },
    { title: 'Synthesize', detail: 'Merge confirmed claims into grounded findings' },
  ],
}

const VOTES_PER_CLAIM = 3
const REFUTATIONS_REQUIRED = 2
const MAX_FETCH = 15
const MAX_VERIFY_CLAIMS = 25

const SCOPE_SCHEMA = {
  type: 'object',
  properties: {
    angles: {
      type: 'array',
      minItems: 3,
      maxItems: 6,
      items: {
        type: 'object',
        properties: {
          label: { type: 'string' },
          query: { type: 'string' },
          rationale: { type: 'string' },
        },
        required: ['label', 'query'],
      },
    },
  },
  required: ['angles'],
}

const SEARCH_SCHEMA = {
  type: 'object',
  properties: {
    results: {
      type: 'array',
      maxItems: 6,
      items: {
        type: 'object',
        properties: {
          url: { type: 'string' },
          title: { type: 'string' },
          snippet: { type: 'string' },
          relevance: { type: 'string' },
        },
        required: ['url', 'title'],
      },
    },
  },
  required: ['results'],
}

const EXTRACT_SCHEMA = {
  type: 'object',
  properties: {
    claims: {
      type: 'array',
      items: {
        type: 'object',
        properties: {
          statement: { type: 'string' },
          source_url: { type: 'string' },
          quote: { type: 'string' },
        },
        required: ['statement', 'source_url'],
      },
    },
  },
  required: ['claims'],
}

const VERDICT_SCHEMA = {
  type: 'object',
  properties: {
    verdict: { type: 'string', enum: ['supported', 'refuted', 'unverified'] },
    reason: { type: 'string' },
  },
  required: ['verdict', 'reason'],
}

const SYNTHESIS_SCHEMA = {
  type: 'object',
  properties: {
    summary: { type: 'string' },
    findings: {
      type: 'array',
      items: {
        type: 'object',
        properties: {
          claim: { type: 'string' },
          confidence: { type: 'string', enum: ['high', 'medium', 'low'] },
          sources: { type: 'array', items: { type: 'string' } },
        },
        required: ['claim', 'confidence', 'sources'],
      },
    },
    unresolved: { type: 'array', items: { type: 'string' } },
  },
  required: ['summary', 'findings'],
}

const QUESTION = (typeof args === 'string' && args.trim()) || ''
if (!QUESTION) {
  return { error: "No research question provided. Pass it as args: workflow({ name: 'deep-research', args: '<question>' })." }
}

phase('Scope')
const scope = await agent(
  `Split this research question into 5 complementary, concrete search angles:\n${QUESTION}`,
  { label: 'scope', phase: 'Scope', schema: SCOPE_SCHEMA }
)
if (!scope || !scope.angles || !scope.angles.length) {
  return { error: 'Failed to scope research angles.' }
}

const seenUrls = new Set()
let fetchCount = 0

phase('Search')
const batches = await pipeline(
  scope.angles,
  angle => agent(
    `Search for authoritative sources answering this angle of "${QUESTION}".\nAngle: ${angle.label}\nQuery: ${angle.query}\nReturn top 4-6 relevant URLs ranked by relevance.`,
    { label: `search:${angle.label}`, phase: 'Search', schema: SEARCH_SCHEMA }
  ),
  (searchRes, angle) => {
    if (!searchRes || !searchRes.results) return []
    const picked = []
    for (const r of searchRes.results) {
      const url = (r.url || '').trim()
      if (!url || seenUrls.has(url) || fetchCount >= MAX_FETCH) continue
      seenUrls.add(url)
      fetchCount += 1
      picked.push(r)
    }
    if (!picked.length) return []
    return agent(
      `Fetch and extract concrete verifiable claims (with exact source_url and supporting quote) for "${QUESTION}" from these sources:\n${JSON.stringify(picked)}`,
      { label: `extract:${angle.label}`, phase: 'Search', schema: EXTRACT_SCHEMA }
    ).then(res => (res && res.claims) || [], () => [])
  }
)

const candidates = []
for (const batch of batches) {
  if (!batch) continue
  for (const c of batch) {
    if (candidates.length >= MAX_VERIFY_CLAIMS) break
    candidates.push(c)
  }
}

log(`Extracted ${candidates.length} candidate claims from ${fetchCount} unique sources.`)
if (!candidates.length) {
  return { summary: 'No verifiable claims extracted.', findings: [], confirmed: [], refuted: [], unverified: [] }
}

phase('Verify')
const verified = await parallel(candidates.map((claim, idx) => async () => {
  const votes = await parallel([0, 1, 2].map(v => () =>
    agent(
      `Independently verify this claim against available sources/tools. Be skeptical and check for contradictions.\nClaim: ${JSON.stringify(claim)}\nVote #${v + 1} of ${VOTES_PER_CLAIM}.`,
      { label: `verify:${idx + 1}#${v + 1}`, phase: 'Verify', schema: VERDICT_SCHEMA }
    )
  ))
  const valid = votes.filter(Boolean)
  if (!valid.length) {
    return { claim, status: 'infra_error', votes: [] }
  }
  const refutations = valid.filter(v => v.verdict === 'refuted').length
  const supports = valid.filter(v => v.verdict === 'supported').length
  const status = refutations >= REFUTATIONS_REQUIRED ? 'refuted' : (supports >= 1 ? 'survives' : 'unverified')
  return { claim, status, votes: valid }
}))

const confirmed = verified.filter(v => v && v.status === 'survives')
const refuted = verified.filter(v => v && v.status === 'refuted')
const unverified = verified.filter(v => v && (v.status === 'unverified' || v.status === 'infra_error'))

phase('Synthesize')
try {
  const synth = await agent(
    `Synthesize a concise, grounded research report answering:\n${QUESTION}\n\nConfirmed claims:\n${JSON.stringify(confirmed)}\n\nRefuted:\n${JSON.stringify(refuted)}\n\nUnverified:\n${JSON.stringify(unverified)}`,
    { label: 'synthesize', phase: 'Synthesize', schema: SYNTHESIS_SCHEMA }
  )
  if (synth) {
    return { ...synth, confirmed, refuted, unverified }
  }
} catch (e) {
  log(`Synthesis failed: ${e.message}`)
}
return {
  summary: `Synthesis unavailable; returning ${confirmed.length} verified claims unmerged.`,
  findings: [],
  confirmed,
  refuted,
  unverified,
}
"#;

pub const REVIEW_CHANGES_SCRIPT: &str = r#"export const meta = {
  name: 'review-changes',
  description: 'Review changes across dimensions and adversarially verify findings',
  whenToUse: 'Use for multi-dimensional code or design review where each reviewer output gets adversarially checked.',
  phases: [
    { title: 'Review', detail: 'Inspect target across correctness, security, and performance dimensions' },
    { title: 'Verify', detail: 'One adversarial verifier per reviewer dimension' },
  ],
}

const FINDINGS_SCHEMA = {
  type: 'object',
  properties: {
    findings: {
      type: 'array',
      items: {
        type: 'object',
        properties: {
          title: { type: 'string' },
          location: { type: 'string' },
          severity: { type: 'string', enum: ['high', 'medium', 'low'] },
          evidence: { type: 'string' },
        },
        required: ['title', 'evidence'],
      },
    },
  },
  required: ['findings'],
}

const VERDICTS_SCHEMA = {
  type: 'object',
  properties: {
    verdicts: {
      type: 'array',
      items: {
        type: 'object',
        properties: {
          title: { type: 'string' },
          confirmed: { type: 'boolean' },
          note: { type: 'string' },
        },
        required: ['title', 'confirmed'],
      },
    },
  },
  required: ['verdicts'],
}

const TARGET = typeof args === 'string' && args.trim() ? args.trim() : JSON.stringify(args || 'current workspace changes')
const DIMENSIONS = [
  { key: 'bugs', prompt: `Review for logic bugs, race conditions, and edge-case defects in: ${TARGET}` },
  { key: 'security', prompt: `Review for security vulnerabilities, permission bypass, and input validation defects in: ${TARGET}` },
  { key: 'perf', prompt: `Review for algorithmic bottlenecks, unnecessary allocations, and concurrency issues in: ${TARGET}` },
]

const results = await pipeline(
  DIMENSIONS,
  d => agent(d.prompt, { label: `review:${d.key}`, phase: 'Review', schema: FINDINGS_SCHEMA }),
  (res, d) => {
    const findings = (res && res.findings) || []
    if (!findings.length) return { dimension: d.key, findings: [], verdicts: [] }
    return agent(
      `Adversarially verify each finding below against actual files and report whether it is confirmed:\n${JSON.stringify(findings)}`,
      { label: `verify:${d.key}`, phase: 'Verify', schema: VERDICTS_SCHEMA }
    ).then(
      v => ({ dimension: d.key, findings, verdicts: (v && v.verdicts) || [] }),
      e => ({ dimension: d.key, error: e.message, findings, verdicts: [] })
    )
  }
)

return results.filter(Boolean)
"#;

pub fn builtin_names() -> &'static [&'static str] {
    &["deep-research", "review-changes"]
}

pub fn builtin_script(name: &str) -> Option<&'static str> {
    match name {
        "deep-research" => Some(DEEP_RESEARCH_SCRIPT),
        "review-changes" => Some(REVIEW_CHANGES_SCRIPT),
        _ => None,
    }
}
