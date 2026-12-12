/**
 * Vite 编译期 CSS 物理方向属性 → CSS Logical Properties 自动转换插件（零依赖）。
 * 同步自 desktop 端，保持独立子模块自包含（不跨父仓库引用），确保独立克隆与 CI 构建零断链。
 */

const PHYSICAL_PROP_MAP = new Map([
  ['margin-left', 'margin-inline-start'],
  ['margin-right', 'margin-inline-end'],
  ['padding-left', 'padding-inline-start'],
  ['padding-right', 'padding-inline-end'],
  ['left', 'inset-inline-start'],
  ['right', 'inset-inline-end'],
  ['border-left', 'border-inline-start'],
  ['border-left-width', 'border-inline-start-width'],
  ['border-left-style', 'border-inline-start-style'],
  ['border-left-color', 'border-inline-start-color'],
  ['border-right', 'border-inline-end'],
  ['border-right-width', 'border-inline-end-width'],
  ['border-right-style', 'border-inline-end-style'],
  ['border-right-color', 'border-inline-end-color'],
  ['border-top-left-radius', 'border-start-start-radius'],
  ['border-bottom-left-radius', 'border-end-start-radius'],
  ['border-top-right-radius', 'border-start-end-radius'],
  ['border-bottom-right-radius', 'border-end-end-radius'],
  ['scroll-margin-left', 'scroll-margin-inline-start'],
  ['scroll-margin-right', 'scroll-margin-inline-end'],
  ['scroll-padding-left', 'scroll-padding-inline-start'],
  ['scroll-padding-right', 'scroll-padding-inline-end']
])

const VALUE_KEYWORD_MAP = new Map([
  ['text-align', { left: 'start', right: 'end' }]
])

const RTL_IGNORE_RE = /\/\*!?\s*rtl:ignore\s*\*\//i

function isCenterInsetValue(normalized) {
  if (normalized === '50%') return true
  if (!normalized.startsWith('calc(') || !normalized.endsWith(')')) return false
  const inner = normalized.slice(5, -1).trim()
  if (
    inner === '50%' ||
    inner.startsWith('50% ') ||
    inner.startsWith('50%+') ||
    inner.startsWith('50%-')
  ) {
    return true
  }
  const compact = inner.replace(/\s+/g, '')
  return compact === '1/2*100%' || compact === '100%*1/2'
}

function normalizeValueForCheck(rawValue) {
  return rawValue
    .replace(/\/\*[\s\S]*?\*\//g, '')
    .replace(/!important\s*$/i, '')
    .trim()
    .toLowerCase()
}

function transformDeclaration(segment, ignoreNext) {
  if (ignoreNext || RTL_IGNORE_RE.test(segment)) {
    return segment
  }

  let colonIdx = -1
  let parenDepth = 0
  let quote = ''
  for (let i = 0; i < segment.length; i++) {
    const ch = segment[i]
    if (quote) {
      if (ch === '\\') {
        i++
      } else if (ch === quote) {
        quote = ''
      }
      continue
    }
    if (ch === '\\') {
      i++
      continue
    }
    if (ch === '/' && segment[i + 1] === '*') {
      const end = segment.indexOf('*/', i + 2)
      if (end === -1) break
      i = end + 1
      continue
    }
    if (ch === '"' || ch === "'") {
      quote = ch
      continue
    }
    if (ch === '(') {
      parenDepth++
      continue
    }
    if (ch === ')') {
      if (parenDepth > 0) parenDepth--
      continue
    }
    if (ch === ':' && parenDepth === 0) {
      colonIdx = i
      break
    }
  }

  if (colonIdx === -1) return segment

  const rawProp = segment.slice(0, colonIdx)
  const rawValue = segment.slice(colonIdx + 1)

  const propMatch = rawProp.match(/^([\s\S]*?)([a-zA-Z_-][a-zA-Z0-9_-]*)(\s*)$/)
  if (!propMatch) return segment

  const [, leading, propName, trailing] = propMatch
  const lowerProp = propName.toLowerCase()

  if (lowerProp.startsWith('--') || leading.trimStart().startsWith('@')) {
    return segment
  }

  const logicalProp = PHYSICAL_PROP_MAP.get(lowerProp)
  if (logicalProp) {
    if (lowerProp === 'left' || lowerProp === 'right') {
      const normalized = normalizeValueForCheck(rawValue)
      if (isCenterInsetValue(normalized)) {
        return segment
      }
    }
    return `${leading}${logicalProp}${trailing}:${rawValue}`
  }

  const valueMap = VALUE_KEYWORD_MAP.get(lowerProp)
  if (valueMap) {
    const valMatch = rawValue.match(/^(\s*)(left|right)(\s*(?:!important)?\s*)$/i)
    if (valMatch) {
      const [, vLead, keyword, vTrail] = valMatch
      const mapped = valueMap[keyword.toLowerCase()]
      if (mapped) {
        return `${rawProp}:${vLead}${mapped}${vTrail}`
      }
    }
  }

  return segment
}

export function transformCssToLogical(css) {
  if (!css || typeof css !== 'string') return css

  const out = []
  const stack = []
  let stmtStart = 0
  let parenDepth = 0
  let quote = ''
  let pendingIgnore = false

  const isInSkippedBlock = () => stack.some(s => s.isKeyframes || s.ignoreBlock)

  for (let i = 0; i < css.length; i++) {
    const ch = css[i]

    if (quote) {
      if (ch === '\\') {
        i++
      } else if (ch === quote) {
        quote = ''
      }
      continue
    }

    // 跳过引号外的 CSS 转义（如 Tailwind 任意值选择器 .before\:content-\[\'\'\]）
    if (ch === '\\') {
      i++
      continue
    }

    if (ch === '/' && css[i + 1] === '*') {
      const end = css.indexOf('*/', i + 2)
      if (end === -1) break
      const commentText = css.slice(i, end + 2)
      if (RTL_IGNORE_RE.test(commentText)) {
        pendingIgnore = true
      }
      i = end + 1
      continue
    }

    if (ch === '"' || ch === "'") {
      quote = ch
      continue
    }

    if (ch === '(') {
      parenDepth++
      continue
    }

    if (ch === ')') {
      if (parenDepth > 0) parenDepth--
      continue
    }

    if (parenDepth > 0) continue

    if (ch === '{') {
      const prelude = css.slice(stmtStart, i)
      const trimmedPrelude = prelude.replace(/\/\*[\s\S]*?\*\//g, '').trim().toLowerCase()
      const isKeyframes = /^@(?:-webkit-|-moz-|-o-)?keyframes\b/.test(trimmedPrelude)
      const ignoreBlock = pendingIgnore || RTL_IGNORE_RE.test(prelude)
      stack.push({ isKeyframes, ignoreBlock })
      out.push(prelude, '{')
      stmtStart = i + 1
      pendingIgnore = false
      continue
    }

    if (ch === ';' || ch === '}') {
      const segment = css.slice(stmtStart, i)
      if (stack.length > 0 && !isInSkippedBlock()) {
        out.push(transformDeclaration(segment, pendingIgnore))
      } else {
        out.push(segment)
      }
      out.push(ch)
      if (ch === '}' && stack.length > 0) {
        stack.pop()
      }
      stmtStart = i + 1
      pendingIgnore = false
      continue
    }
  }

  if (stmtStart < css.length) {
    out.push(css.slice(stmtStart))
  }

  return out.join('')
}

const EXCLUDED_CSS_QUERY_RE = /[?&](?:worker|sharedworker|raw|url|commonjs-proxy)\b/

export function cssLogicalRtlPlugin() {
  return {
    name: 'ff-css-logical-rtl',
    transform(code, id) {
      if (EXCLUDED_CSS_QUERY_RE.test(id)) return null
      const cleanId = id.split('?')[0]
      if (!cleanId.endsWith('.css')) return null
      const transformed = transformCssToLogical(code)
      if (transformed === code) return null
      return {
        code: transformed,
        map: null
      }
    }
  }
}

export default cssLogicalRtlPlugin
