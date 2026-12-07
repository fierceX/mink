/**
 * The shiki core behind `highlight.ts`, isolated behind a dynamic import.
 *
 * Nothing here is needed to paint the first screen: no code surface exists until
 * a session renders a fence or a file preview. Keeping these imports static
 * nevertheless put them in the boot graph — `App → Conversation → MarkdownText
 * → render.tsx → CodeBlock`, plus `App → EmptyState/SidebarRoot →
 * ui/primitives/index.ts → code-highlighting.ts`, both reach `highlight.ts`
 * statically, so the shiki core, its engine and the three boot grammars
 * (typescript, shellscript, json) shipped in the entry's modulepreload list —
 * roughly 390 KB of the startup script graph for a screen that has no code on
 * it.
 *
 * `highlight.ts` therefore imports this module only on idle and renders plain
 * text until it resolves. The instance is still built synchronously *here*, so
 * once it exists every caller keeps the original synchronous API.
 */

import { createHighlighterCoreSync, createCssVariablesTheme } from 'shiki/core'
import { createJavaScriptRegexEngine, defaultJavaScriptRegexConstructor } from 'shiki/engine/javascript'
import langTs from '@shikijs/langs/typescript'
import langBash from '@shikijs/langs/shellscript'
import langJson from '@shikijs/langs/json'
import type { HighlighterCore, LanguageRegistration } from 'shiki/core'

/** Types `highlight.ts` names without pulling this module into the boot graph. */
export type { GrammarState, HighlighterCore, ThemedToken } from 'shiki/core'

/** A shiki grammar module's default export: the registrations one import adds. */
export type LangModule = { default: LanguageRegistration[] }

/**
 * Grammars registered when the singleton is created; each entry's own `name` is
 * the id `codeToTokens`/`codeToHtml` resolve. The JS-family aliases (js/jsx/ts/tsx)
 * resolve to the TypeScript grammar rather than a separate one: it tokenizes
 * plain TS/JS exactly, and JSX/TSX approximately (shiki's TS grammar is not the
 * dedicated TSX grammar, so JSX elements tokenize imperfectly) — an accepted
 * trade to keep the boot set to one JS-family grammar. Every other language in
 * the shared extension table loads lazily through `LAZY_GRAMMARS`.
 */
const BOOT_LANGS = [langTs, langBash, langJson]

/** Representative paths through every boot grammar, compiled before user content is timed. */
const BOOT_GRAMMAR_WARMUPS = [
  { lang: 'typescript', code: 'const answer: number = 42' },
  { lang: 'shellscript', code: 'printf \'%s\\n\' "$HOME"' },
  { lang: 'json', code: '{"ready":true}' },
] as const

/**
 * Construct and pre-tokenize the boot grammars.
 *
 * Pre-tokenizing keeps the first real fence off the compile path: the client
 * regex engine compiles each TextMate pattern when its scanner is created, and
 * shiki otherwise defers patterns longer than 3,000 characters until their
 * first match — that compilation counts against shiki's 500 ms per-line budget
 * and can return a partial token stream under host contention. `forgiving`
 * plus the infinite `lazyCompileLength` make the engine compile eagerly here,
 * leaving the same budget in place for scanning user content.
 * @returns the warmed singleton.
 */
export function createBootHighlighter(): HighlighterCore {
  const instance = createHighlighterCoreSync({
    themes: [
      createCssVariablesTheme({
        name: 'css-variables',
        variablePrefix: '--shiki-',
        fontStyle: true,
      }),
    ],
    langs: BOOT_LANGS,
    engine: createJavaScriptRegexEngine({
      forgiving: true,
      regexConstructor: pattern => defaultJavaScriptRegexConstructor(pattern, {
        lazyCompileLength: Number.POSITIVE_INFINITY,
      }),
    }),
  })
  for (const sample of BOOT_GRAMMAR_WARMUPS) {
    instance.codeToTokens(sample.code, {
      lang: sample.lang,
      theme: 'css-variables',
      tokenizeTimeLimit: 0,
    })
  }
  return instance
}
