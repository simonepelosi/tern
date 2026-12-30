// Re-records Tern's omp golden fixtures (app/tern/goldens/fixtures/<name>.jsonl, the TSP
// recordings the goldens replay with `surface-play`) from the current omp.
//
//   bun tools/tern/record-omp.ts [--bin PATH] [--omp CMD] [--session FILE] [--keep] [NAME...]
//
// NAMEs (default: all): see `recipes` (omp-idle, omp-tools, omp-picker-models, omp-btw, …).
//
// Every recipe runs omp in a headless Tern (--bin, default target/debug/tern) with a fresh HOME
// and a scripted fake model (tools/tern/omp-rig.ts). Workspaces are rebuilt at fixed paths under
// /tmp (the paths show in the transcript) and removed afterwards unless --keep.
//
// omp-chat resumes a real session instead: --session (or OMP_CHAT_SESSION) names its file;
// its first turn (up to the first answer without tool calls) is resumed in the repo root with
// no model call (a placeholder Anthropic key only lets omp restore the session's model), with
// the images it names copied from the user's omp blob store.
//
// Each recipe ends idle and quits omp, so the fixture's last frames are omp closing; the
// goldens' `until` frames pick the states they show.
//
// --omp is the omp command line run in the pane (default `omp`, which must be the pi checkout).
import { appendFileSync, existsSync, mkdirSync, readFileSync, realpathSync, rmSync, utimesSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { copyBlobs, fresh, git, quote, type Recipe, record, type Rig, ROOT, type Run, SCRATCH, type Script, TERN_DIR } from './omp-rig';

const FIXTURES = join(TERN_DIR, 'goldens', 'fixtures');

const args = process.argv.slice(2);
const option = (flag: string, fallback: string) => {
   const at = args.indexOf(flag);
   return (at >= 0 ? args[at + 1] : undefined) ?? fallback;
};
const bin = option('--bin', join(ROOT, 'target', 'debug', 'tern'));
const omp = option('--omp', 'omp');
const session = option('--session', process.env.OMP_CHAT_SESSION ?? '');
const keep = args.includes('--keep');
const valued = ['--bin', '--omp', '--session'];
const names = args.filter((arg, i) => !arg.startsWith('--') && !valued.includes(args[i - 1] ?? ''));
if (!existsSync(bin)) throw new Error(`no ${bin}: build it first (cargo build -p tern) or pass --bin`);

/** `files` (relative path → content) written under `dir`. */
function writeTree(dir: string, files: Record<string, string>) {
   for (const path in files) {
      mkdirSync(join(dir, path, '..'), { recursive: true });
      writeFileSync(join(dir, path), files[path] ?? '');
   }
}

// ---------------------------------------------------------------------------------------------
// Recipes

const HELLO = 'def main():\n    print("hi")\n\n\nif __name__ == "__main__":\n    main()\n';

/**
 * `cwd` as a checkout on `main` with one modified, two staged and three untracked files (the
 * branch and changes omp's composer facts show), `hello.py` among them.
 */
function demoCheckout(cwd: string) {
   fresh(cwd);
   writeTree(cwd, { 'hello.py': HELLO, 'frames.py': 'CREDITS = 2\n', 'acks.py': 'def ack(s):\n    return s\n', 'README.md': '# demo\n' });
   git(cwd, 'init', '-q');
   git(cwd, 'add', '-A');
   git(cwd, 'commit', '-q', '-m', 'Initial import');
   writeTree(cwd, {
      'README.md': '# demo\n\nFrames out, acks back.\n',
      'frames.py': 'CREDITS = 4\n',
      'acks.py': 'def ack(s):\n    return s + 1\n',
      'notes.md': '- ack after apply\n',
      'credits.py': 'WINDOW = 8\n',
      'replay.py': 'BUFFER = []\n',
   });
   git(cwd, 'add', 'frames.py', 'acks.py');
}

/** The markdown answer omp-streaming streams: a heading, a list and a code block. */
const PLAN_MD =
   "## Plan\n\nTern renders omp natively:\n\n- **frames** carry ops\n- *acks* return credits\n- blobs stay out of band\n\n```rust\nfn main() {\n    println!(\"hello, tern\");\n}\n```\n\nThat's the whole loop.";

/** The three turns behind omp-picker-copy (as omp-picker-tree's first three). */
const TIMELINE: Script = {
   'Find where acks are handled': [
      { tools: [{ name: 'grep', args: { i: 'Finding acks', pattern: 'hi', path: '.' } }] },
      { tools: [{ name: 'read', args: { i: 'Reading hello.py', path: 'hello.py' } }] },
      {
         text: 'Acks are handled in `hello.py`:\n\n```python\ndef main():\n    print("hi")\n```\n\n> Frames flow out, acks flow back.\n\nThe protocol is described at https://example.com/tsp.',
      },
   ],
   'Run it': [
      { tools: [{ name: 'bash', args: { i: 'Running hello.py', command: 'python3 hello.py' } }] },
      { text: 'It prints `hi` and exits.' },
   ],
   Thanks: [{ text: 'Anytime.' }],
};

/**
 * The model hub's world (omp-picker-models and its kin): fake keys for eight bundled providers
 * so the catalog is full, and no network, so discovery fails at once (a dead proxy).
 */
const HUB_ENV: Record<string, string> = {
   ...Object.fromEntries(
      ['ANTHROPIC', 'OPENAI', 'GEMINI', 'OPENROUTER', 'XAI', 'MISTRAL', 'GROQ', 'DEEPSEEK'].map(p => [`${p}_API_KEY`, 'sk-fake']),
   ),
   HTTP_PROXY: 'http://127.0.0.1:9',
   HTTPS_PROXY: 'http://127.0.0.1:9',
   ALL_PROXY: 'http://127.0.0.1:9',
   NO_PROXY: '127.0.0.1,localhost',
};

/** The hub's roles: four assigned, the default one with a fallback chain, one model chain. */
const HUB_ROLES = `modelRoles:
  default: demo/demo
  smol: anthropic/claude-haiku-4-5:low
  slow: anthropic/claude-opus-4-8:high
  plan: openai/gpt-5.5:xhigh
retry:
  fallbackChains:
    default:
      - anthropic/claude-sonnet-4-6
      - openai/gpt-5.5
    anthropic/*:
      - openrouter/anthropic/claude-sonnet-4.6
`;

/** A /model hub recipe on the demo checkout at `size`, driven by `drive` once the hub is open. */
function hub(drive: (run: Run) => Promise<void>, extra: Partial<Recipe> = {}): Recipe {
   return {
      cwd: '/tmp/omp-hub-demo',
      workspace: '/tmp/omp-hub-demo',
      reasoning: true,
      env: HUB_ENV,
      setup(cwd, _scratch, home) {
         demoCheckout(cwd);
         appendFileSync(join(home, '.omp', 'agent', 'config.yml'), HUB_ROLES);
      },
      command: () => '--model demo/demo',
      async drive(run) {
         await run.rig.type('/model');
         await run.rig.settle(400);
         run.mark('slash');
         await run.rig.key('Enter');
         await run.rig.settle(1500);
         run.mark('hub');
         await drive(run);
      },
      quit: closeAndQuit,
      ...extra,
   };
}

/**
 * Closes what is open (Escape) and quits omp with a double Ctrl+C, whatever the composer holds;
 * again until omp's surface ends (a picker's own Escape may only clear its query).
 */
async function closeAndQuit(rig: Rig) {
   const from = rig.text().length;
   const gone = () => rig.text().indexOf('"verb":"x","params":{},"body":{"id":"s:1"', from) >= 0;
   for (let i = 0; i < 4 && !gone(); i++) {
      await rig.key('Escape', 500);
      await rig.key('Control+c', 300);
      await rig.key('Control+c', 800);
   }
}

/** A session file (format 3) in omp home `home`'s store for `cwd`, last touched `age` seconds ago. */
function seedSession(
   home: string,
   cwd: string,
   session: { id: string; title?: string; age: number; turns: [string, string][]; tail?: Record<string, unknown>; parent?: string },
) {
   const real = realpathSync(cwd);
   const dir = join(home, '.omp', 'agent', 'sessions', `--${real.replace(/^\//, '').replace(/\//g, '-')}--`);
   mkdirSync(dir, { recursive: true });
   const touched = Date.now() / 1000 - session.age;
   const created = touched - 600;
   const iso = new Date(created * 1000).toISOString();
   const path = join(dir, `${iso.replace(/[:.]/g, '-')}_${session.id}.jsonl`);
   const lines: unknown[] = [
      {
         type: 'session',
         version: 3,
         id: session.id,
         timestamp: iso,
         cwd: real,
         ...(session.title ? { title: session.title, titleSource: 'auto' } : {}),
         ...(session.parent ? { parentSession: session.parent } : {}),
      },
   ];
   let parent: string | null = null;
   const entry = (message: Record<string, unknown>) => {
      const id = `${session.id.slice(-4)}${String(lines.length).padStart(4, '0')}`;
      lines.push({ type: 'message', id, parentId: parent, timestamp: iso, message: { timestamp: Math.round(created * 1000), ...message } });
      parent = id;
   };
   for (const [role, text] of session.turns) {
      entry({
         role,
         content: [{ type: 'text', text }],
         ...(role === 'assistant'
            ? {
                 api: 'openai-completions',
                 provider: 'demo',
                 model: 'demo',
                 stopReason: 'stop',
                 usage: { input: 1200, output: 80, cacheRead: 0, cacheWrite: 0, totalTokens: 1280 },
              }
            : {}),
      });
   }
   if (session.tail) entry(session.tail);
   writeFileSync(path, `${lines.map(line => JSON.stringify(line)).join('\n')}\n`);
   utimesSync(path, touched, touched);
   return path;
}

/** Five sessions for /resume: two today (one a fork), two earlier in `cwd`, one in `other`. */
function seedSessions(home: string, cwd: string, other: string) {
   const hour = 3600;
   const day = 86_400;
   const frame = seedSession(home, cwd, {
      id: '01a0e957-0000-7000-8000-000000000001',
      title: 'Frame ack sequencing',
      age: 2 * hour + 240,
      turns: [
         ['user', 'How should Tern ack TSP frames when the credit window runs out?'],
         [
            'assistant',
            'Ack **after** the frame is applied, never on receipt.\n\n- each `f` carries `s`\n- the terminal answers `ack {sf, s}`\n- omp keeps at most `credits` frames in flight\n\nWhen the window is full omp marks the surface dirty and coalesces: the next ack flushes one frame with every pending op.',
         ],
      ],
   });
   seedSession(home, cwd, {
      id: '01a0e957-0000-7000-8000-000000000002',
      title: 'Picker preview layout',
      age: 25 * 60,
      turns: [
         ['user', 'Lay out the session picker preview: title, facts, then the conversation.'],
         [
            'assistant',
            'The preview pane is 340px on the side. It shows the title at 17/550, a two-column fact grid, then a Conversation section with the first prompt and an excerpt of the last answer.',
         ],
         ['user', 'Now run the picker tests.'],
      ],
      tail: { role: 'toolResult', toolCallId: 'call_x', toolName: 'bash', content: [{ type: 'text', text: '5 pass' }] },
      parent: frame,
   });
   seedSession(home, cwd, {
      id: '01a0e957-0000-7000-8000-000000000003',
      title: 'Theme token audit',
      age: 12 * day,
      turns: [
         ['user', 'Audit which omp theme tokens reach the native palette and which are ignored.'],
         [
            'assistant',
            'All `md*`, `syntax*` and `tool*Bg` tokens map to `--sf-p-*` properties. `border`, `borderAccent` and `borderMuted` are ignored on the native path: rings come from `--l1..--l4`.',
         ],
      ],
   });
   seedSession(home, cwd, {
      id: '01a0e957-0000-7000-8000-000000000004',
      age: 40 * day,
      turns: [['user', 'fix the flaky resize test in lib/term']],
      tail: {
         role: 'assistant',
         content: [{ type: 'text', text: 'The provider returned an error.' }],
         stopReason: 'error',
         api: 'openai-completions',
         provider: 'demo',
         model: 'demo',
      },
   });
   seedSession(home, other, {
      id: '01a0e957-0000-7000-8000-000000000005',
      title: 'Release notes draft',
      age: 3 * day,
      turns: [
         ['user', 'Draft release notes for 14.2 from the changelog.'],
         ['assistant', '## 14.2\n\n- Native pickers for models, sessions and history\n- Faster resume search'],
      ],
   });
}

/** A /resume recipe over `seedSessions`, driven by `drive` once the picker is open. */
function resume(drive: (run: Run) => Promise<void>): Recipe {
   return {
      cwd: '/tmp/omp-resume/omp-demo',
      workspace: '/tmp/omp-resume',
      setup(cwd, _scratch, home) {
         demoCheckout(cwd);
         fresh('/tmp/omp-resume/omp-other');
         seedSessions(home, cwd, '/tmp/omp-resume/omp-other');
      },
      command: () => '--model demo/demo',
      async drive(run) {
         await run.slash('/resume');
         await drive(run);
      },
      quit: closeAndQuit,
   };
}

/** Old and new `app/tern-surface/src/kinds/diff.rs` for omp-app-git. */
const DIFF_RS: { old: string; edits: [string, string][] } = {
   old: `//! Unified and split diffs.

use std::ops::Range;

/// Cells past which \`auto\` shows old and new side by side.
pub const SPLIT_CELLS: usize = 120;

/// One side of a diff line.
pub struct Line {
    pub number: usize,
    pub text: String,
}

/// Draws a unified diff.
pub fn render(lines: &[Line], split: bool) -> Vec<String> {
    let mut out = Vec::new();
    for line in lines {
        out.push(format!("{:>4} {}", line.number, line.text));
    }
    if split {
        out.push(String::from("split"));
    }
    out
}

/// Word ranges that changed between two lines.
pub fn emphasis(old: &str, new: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    // Word by word; offsets are the new side's.
    let mut start = 0;
    for (a, b) in old.split(' ').zip(new.split(' ')) {
        if a != b {
            ranges.push(start..start + b.len());
        }
        start += b.len() + 1;
    }
    ranges
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_lines_have_no_emphasis() {
        assert!(emphasis("a b", "a b").is_empty());
    }
}
`,
   edits: [
      ['= 120;', '= 132;'],
      [
         'pub fn render(lines: &[Line], split: bool) -> Vec<String> {\n    let mut out = Vec::new();',
         'pub fn render(lines: &[Line], layout: Layout) -> Vec<String> {\n    let width = lines.iter().map(|l| l.number.to_string().len()).max().unwrap_or(1);\n    let mut out = Vec::with_capacity(lines.len());',
      ],
      ['"{:>4} {}"', '"{:>width$} {}"'],
      ['    if split {', '    if layout == Layout::Split {'],
      [
         '/// Word ranges',
         '/// How a diff is laid out.\n#[derive(Clone, Copy, PartialEq, Eq)]\npub enum Layout {\n    Unified,\n    Split,\n}\n\n/// Word ranges',
      ],
      [
         '        assert!(emphasis("a b", "a b").is_empty());\n    }\n',
         '        assert!(emphasis("a b", "a b").is_empty());\n    }\n\n    #[test]\n    fn changed_words_are_emphasised() {\n        assert_eq!(emphasis("a b", "a c"), vec![2..3]);\n    }\n',
      ],
   ],
};

/** `text` with each `[from, to]` replaced once. */
function edit(text: string, edits: [string, string][]) {
   return edits.reduce((out, [from, to]) => {
      if (!out.includes(from)) throw new Error(`edit: no ${JSON.stringify(from)}`);
      return out.replace(from, to);
   }, text);
}

/** 214 lines of stylesheet for the untracked file in omp-app-git. */
/** The omp-ask recipe's form: context, a required textarea, radios, checkboxes, six radios and a loose input. */
const ASK_FORM = `<form>
<fieldset><legend>Replay buffer: what should it hold?</legend>
<h3>What the code already does (branch feat/credit-window)</h3>
<ul>
<li><b>Credits:</b> <code>Session::give(n)</code> exists (<code>credits::give</code>, <code>Window::advance</code>, saturating). It tops the window up once per ack, for every stream at once.</li>
<li><b>Replay:</b> frames past the window are dropped in <code>Session::recv</code>: a <code>Frame::Data</code> with <code>seq &gt; window.end</code> never reaches its stream.</li>
<li><b>Tests:</b> only <code>tests/credits.rs</code> covers the window; no stalled-reader case in <code>tests/</code>.</li>
</ul>
<label>What should a parked frame keep, and when may the buffer let it go? <textarea name="buffer" rows="2" required></textarea></label>
</fieldset>
<fieldset><legend>Policy: what happens to frames past the window?</legend>
<label><input type="radio" name="policy" value="park" checked> Park until credits return</label>
<label><input type="radio" name="policy" value="drop"> Drop and let the sender retry</label>
<label><input type="radio" name="policy" value="nack"> NACK so the sender backs off</label>
<label><input type="radio" name="policy" value="grow"> Grow the window for that stream</label>
</fieldset>
<fieldset><legend>Tests: which should land with it?</legend>
<label><input type="checkbox" name="tests" value="stall"> Stalled reader unblocks after <code>give(n)</code></label>
<label><input type="checkbox" name="tests" value="saturate"> Window saturates at <code>u32::MAX</code></label>
<label><input type="checkbox" name="tests" value="reset"> Reset drops parked frames</label>
</fieldset>
<fieldset><legend>Rollout: when does it turn on?</legend>
<label><input type="radio" name="rollout" value="flag"> Behind a flag</label>
<label><input type="radio" name="rollout" value="default"> Default on</label>
<label><input type="radio" name="rollout" value="minor"> Next minor release</label>
<label><input type="radio" name="rollout" value="soak"> After a two-week soak test</label>
<label><input type="radio" name="rollout" value="never"> Never, keep it opt-in</label>
<label><input type="radio" name="rollout" value="team"> Ask the team first</label>
</fieldset>
<label>Anything I should watch for in review? <input name="review" placeholder="optional"></label>
</form>`;

/** The omp-ask-swipe recipe's deck: four yes/no cards, a Mermaid diagram, an inline SVG, bullets and words alone. */
const DECK = `<form>
  <p>Review found four things. Which should I fix in this PR?</p>
  <booldeck yes="Fix" no="Ignore">
    <card name="n_plus_one">
      <pre class="mermaid">flowchart LR
  orders --> q1
  orders --> q2
  orders --> q3</pre>
      <p>N+1 queries in /orders</p>
      <p>12 queries per page load; one join fixes it.</p>
    </card>
    <card name="badge"><svg viewBox="0 0 320 160" aria-label="Unread badge"><rect width="320" height="160" rx="16" fill="#1f2937"/><circle cx="250" cy="50" r="28" fill="#ef4444"/><text x="250" y="58" font-size="24" text-anchor="middle" fill="#fff">3</text><text x="32" y="110" font-size="22" fill="#e5e7eb">Inbox</text></svg><p>Badge count lags after logout</p></card>
    <card name="flaky"><p>Flaky upload test</p><ul><li>fails 1 in 20 on CI</li><li>5s timeout on a cold cache</li></ul></card>
    <card name="typo"><p>Typo in the settings page title</p></card>
  </booldeck>
</form>`;

/** The middle of the first element matching `selector` in the pane, in viewport points. */
async function middle(rig: Rig, selector: string): Promise<[number, number]> {
   const dump = JSON.parse(await rig.ctl('dump', selector)) as { elements?: { rect: [number, number, number, number] }[] };
   const rect = dump.elements?.[0]?.rect;
   if (!rect) throw new Error(`no ${selector} in the pane`);
   return [rect[0] + rect[2] / 2, rect[1] + rect[3] / 2];
}

function appsCss() {
   const lines = ['/* Native omp apps: git, ps, cleanse. */', ''];
   const parts = ['bar', 'where', 'path', 'stat', 'tools', 'side', 'head', 'title', 'branch', 'changes', 'sechead', 'files', 'summary'];
   for (const part of parts) {
      for (const state of ['', ':hover']) {
         lines.push(`.omp-app-git-${part}${state} {`, '   display: flex;', '   gap: var(--gap-sm);', '   align-items: center;');
         lines.push(`   color: var(--fg-${state ? 'strong' : 'muted'});`, '   padding: 0 var(--pad-sm);', '}', '');
      }
   }
   while (lines.length < 214) lines.push('');
   return `${lines.join('\n')}\n`;
}

/** The prompt omp-transcript-error's provider fails. */
const OVERLOADED = 'Check whether the frame loop is overloaded under load.';

const recipes: Record<string, Recipe> = {
   // omp at rest: the welcome splash settled over the empty chat, the composer under it.
   'omp-idle': {
      cwd: '/tmp/omp-idle-demo',
      workspace: '/tmp/omp-idle-demo',
      reasoning: true,
      setup: demoCheckout,
      command: () => '--model demo/demo',
      async drive({ rig, mark }) {
         await rig.settle(2000);
         mark('idle');
      },
   },

   // An answer streaming in slowly: a heading, a list and a code block arriving piece by piece.
   'omp-streaming': {
      cwd: '/tmp/omp-streaming-demo',
      workspace: '/tmp/omp-streaming-demo',
      reasoning: true,
      pace: 150,
      script: () => ({ 'Explain the frame loop': [{ text: PLAN_MD }] }),
      setup: demoCheckout,
      command: () => '--model demo/demo',
      async drive({ rig, send, finish, mark }) {
         await send('Explain the frame loop');
         await rig.waitFor('fn main');
         mark('streaming');
         await finish('Explain the frame loop');
         mark('done');
      },
   },

   // A thinking section streaming (its head live), then the answer after it.
   'omp-thinking': {
      cwd: '/tmp/omp-thinking-demo',
      workspace: '/tmp/omp-thinking-demo',
      reasoning: true,
      pace: 150,
      script: () => ({
         'How do credits work?': [
            {
               thinking:
                  'The user wants a short answer. Let me think about how frames, acks and credits interact before replying, step by step: the renderer spends a credit per frame and the ack returns it.',
               text: 'Frames flow out, acks flow back, and **credits** bound the in-flight window.',
            },
         ],
      }),
      setup: demoCheckout,
      command: () => '--model demo/demo',
      async drive({ rig, send, finish, mark }) {
         await send('How do credits work?');
         await rig.waitFor('interact before');
         mark('thinking');
         await finish('How do credits work?');
         mark('answer');
      },
   },

   // A request the provider fails (500) on every attempt: the error card under the prompt with
   // the first retry counting down in the working row, then the card alone once the two retries
   // are spent, no banner over the composer repeating it.
   'omp-transcript-error': {
      cwd: '/tmp/omp-error-demo',
      workspace: '/tmp/omp-error-demo',
      script: () => ({ [OVERLOADED]: [{ error: { status: 500, message: 'upstream overloaded', type: 'server_error' } }] }),
      setup(cwd, _scratch, home) {
         demoCheckout(cwd);
         appendFileSync(join(home, '.omp', 'agent', 'config.yml'), 'retry:\n  maxRetries: 2\n  baseDelayMs: 2000\n');
      },
      command: () => '--model demo/demo',
      async drive({ rig, send, mark }) {
         const from = rig.text().length;
         await send(OVERLOADED);
         await rig.waitFor('Retrying · attempt 1 of 2', 30_000, from);
         await Bun.sleep(300);
         mark('retry');
         await rig.waitFor('Retrying · attempt 2 of 2', 30_000, from);
         // The last attempt's card.
         await rig.waitFor('"omp.error"', 30_000, rig.text().length);
         await rig.settle();
         mark('failed');
      },
   },

   // Thirteen turns, each a bash call printing 17 lines (10 shown folded) and a reply; the last
   // one's command still running, then idle, then Ctrl+O expanding every tool card.
   'omp-scrollback': {
      cwd: '/tmp/omp-scrollback-demo',
      workspace: '/tmp/omp-scrollback-demo',
      reasoning: true,
      script: () =>
         Object.fromEntries(
            Array.from({ length: 13 }, (_, t) => [
               `step ${t}`,
               [
                  {
                     tools: [
                        {
                           name: 'bash',
                           args: { i: `Running turn ${t}`, command: `echo turn ${t}; seq 1 16${t === 12 ? '; sleep 4' : ''}` },
                        },
                     ],
                  },
                  { text: `Turn ${t} done.` },
               ],
            ]),
         ),
      setup: demoCheckout,
      command: () => '--model demo/demo',
      async drive({ rig, prompt, send, finish, mark }) {
         for (let t = 0; t < 12; t++) await prompt(`step ${t}`);
         await send('step 12');
         await rig.waitFor('turn 12\\n');
         await rig.settle(800);
         mark('working');
         await finish('step 12');
         mark('idle');
         await rig.key('Control+o');
         await rig.settle();
         mark('expanded');
      },
   },

   // Slash-command completion for `/mo`, then the @-file completion for `@hel`.
   'omp-autocomplete': {
      cwd: '/tmp/omp-autocomplete-demo',
      workspace: '/tmp/omp-autocomplete-demo',
      reasoning: true,
      setup(cwd) {
         demoCheckout(cwd);
         writeTree(cwd, { 'help/README.md': '# help\n', 'helpers/net.py': 'TIMEOUT = 5\n' });
      },
      command: () => '--model demo/demo',
      async drive({ rig, mark }) {
         await rig.type('/');
         await rig.settle(800);
         await rig.type('mo');
         await rig.settle(800);
         mark('slash');
         for (let i = 0; i < 3; i++) await rig.key('Backspace');
         await rig.type('@hel');
         await rig.settle(1200);
         mark('file');
      },
      quit: closeAndQuit,
   },

   // The /model hub: All models, Recent then a group per provider, demo/demo current. `slash`
   // is `/model` typed, its completion strip open.
   'omp-picker-models': hub(async () => {}),

   // The hub searching `sonnet`.
   'omp-picker-models-search': hub(async ({ rig, mark }) => {
      await rig.type('sonnet', 150);
      await rig.settle(1200);
      mark('search');
   }),

   // The hub's Roles scope, the default role's first fallback selected.
   'omp-picker-models-roles': hub(async ({ rig, mark }) => {
      await rig.key('Up', 400);
      await rig.key('Right', 400);
      await rig.key('Down', 400);
      await rig.settle(1200);
      mark('roles');
   }),

   // The hub after Enter on a model: its role-assignment strip.
   'omp-picker-models-assign': hub(async ({ rig, mark }) => {
      await rig.key('Right', 400);
      await rig.key('Down', 400);
      await rig.key('Enter', 400);
      await rig.settle(1200);
      mark('assign');
   }),

   // The hub with a query matching nothing.
   'omp-picker-models-empty': hub(async ({ rig, mark }) => {
      await rig.type('zzqx', 150);
      await rig.settle(1200);
      mark('empty');
   }),

   // The hub on provider `lab`, whose model discovery never answers: skeleton rows.
   'omp-picker-models-loading': hub(
      async ({ rig, mark }) => {
         for (let i = 0; i < 40 && !rig.text().includes('"scope":"provider:lab"'); i++) await rig.key('Down', 400);
         await rig.settle(1500);
         mark('loading');
      },
      {
         providers: url =>
            `  lab:\n    baseUrl: ${url}/slow/v1\n    apiKey: DEMO_KEY\n    api: openai-completions\n    discovery:\n      type: openai-models-list\n      timeoutMs: 120000\n`,
         env: { ...HUB_ENV, DEMO_KEY: 'x' },
      },
   ),

   // The hub in a narrow pane.
   'omp-picker-narrow': hub(async () => {}, { size: [700, 820] }),

   // The Alt+P quick model picker (ESC p: the headless pane's Option key types characters).
   'omp-picker-switch': {
      ...hub(async () => {}),
      async drive({ rig, mark }) {
         await rig.ctl('type', quote('\x1bp'));
         await rig.settle(1500);
         mark('switch');
      },
   },

   // /resume: the sessions of this folder.
   'omp-picker-sessions': resume(async ({ mark }) => {
      mark('sessions');
   }),

   // /resume after Tab: every project's sessions.
   'omp-picker-sessions-all': resume(async ({ rig, mark }) => {
      await rig.key('Tab');
      await rig.settle(1200);
      mark('all');
   }),

   // /resume after Down and Delete: the confirm strip over the second session.
   'omp-picker-sessions-delete': resume(async ({ rig, mark }) => {
      await rig.key('Down', 400);
      await rig.key('Delete');
      await rig.settle(1200);
      mark('delete');
   }),

   // Ctrl+R prompt history searching `deploy` after three prompts.
   'omp-picker-history': {
      cwd: '/tmp/omp-history-demo',
      workspace: '/tmp/omp-history-demo',
      script: () => ({
         'deploy the release to staging': [{ text: 'Deployed to staging.' }],
         'why did the deploy fail on arm64?': [{ text: 'The arm64 runner had no `cross` toolchain.' }],
         'summarize the frame loop': [{ text: 'Frames out, acks back, credits bound the window.' }],
      }),
      setup: demoCheckout,
      command: () => '--model demo/demo',
      async drive({ rig, prompt, mark }) {
         await prompt('deploy the release to staging');
         await prompt('why did the deploy fail on arm64?');
         await prompt('summarize the frame loop');
         await rig.key('Control+r');
         await rig.settle(800);
         await rig.type('deploy', 100);
         await rig.settle(1200);
         mark('history');
      },
      quit: closeAndQuit,
   },

   // /login: every provider with its auth state (keys set for Anthropic, OpenRouter, Copilot),
   // the selection moved down two.
   'omp-picker-login': {
      cwd: '/tmp/omp-login-demo',
      workspace: '/tmp/omp-login-demo',
      env: { ANTHROPIC_API_KEY: 'sk-ant-demo', COPILOT_GITHUB_TOKEN: 'ghu_demo', OPENROUTER_API_KEY: 'sk-or-demo' },
      setup: demoCheckout,
      command: () => '--model demo/demo',
      async drive({ rig, slash, mark }) {
         await slash('/login');
         await rig.key('Down', 400);
         await rig.key('Down', 400);
         await rig.settle(1200);
         mark('login');
      },
      quit: closeAndQuit,
   },

   // Settings › Dark theme: the theme picker over the settings page, the selection moved down
   // two themes and the page restyled live by the one previewed.
   'omp-picker-theme': {
      cwd: '/tmp/omp-theme-demo',
      workspace: '/tmp/omp-theme-demo',
      setup: demoCheckout,
      command: () => '--model demo/demo',
      async drive({ rig, slash, mark }) {
         await slash('/settings');
         await rig.key('Enter', 600);
         await rig.settle(800);
         await rig.key('Down', 600);
         await rig.key('Down', 600);
         await rig.settle(1200);
         mark('theme');
      },
      quit: closeAndQuit,
   },

   // /copy after three turns: the answer with a code block, quote and link selected and descended
   // into, the quote focused.
   'omp-picker-copy': {
      cwd: '/tmp/omp-copy/omp-demo',
      workspace: '/tmp/omp-copy',
      script: () => TIMELINE,
      setup(cwd) {
         fresh(cwd);
         writeTree(cwd, { 'hello.py': HELLO });
      },
      command: () => '--model demo/demo',
      async drive({ rig, prompt, slash, mark }) {
         await prompt('Find where acks are handled');
         await prompt('Run it');
         await prompt('Thanks');
         await slash('/copy');
         for (let i = 0; i < 5; i++) await rig.key('Up', 400);
         await rig.key('Right', 600);
         await rig.key('Down', 600);
         await rig.settle(1200);
         mark('copy');
      },
      quit: closeAndQuit,
   },

   // Bash streaming its output (12 lines: past omp's 10-line preview), then an edit's diff and a
   // read; Ctrl+O expands the bash output.
   'omp-tools': {
      cwd: '/tmp/omp-demo',
      workspace: '/tmp/omp-demo',
      title: 'Demo',
      script: tag => ({
         'Run the demo': [
            { tools: [{ name: 'bash', args: { i: 'Printing lines', command: 'for i in $(seq 12); do echo "line $i"; sleep 0.5; done' } }] },
            {
               tools: [{ name: 'edit', args: { i: 'Greeting tern', input: `${tag('hello.py')}\nPUT 2.=2:\n+    print("hello, tern")\n+    print("bye")\n` } }],
            },
            { tools: [{ name: 'read', args: { i: 'Reading hello.py', path: 'hello.py' } }] },
            { text: 'Done: ran bash, edited `hello.py`, and read it back.' },
         ],
      }),
      setup(cwd) {
         fresh(cwd);
         writeTree(cwd, { 'hello.py': HELLO });
      },
      command: () => '--model demo/demo',
      async drive({ rig, send, finish, mark }) {
         await send('Run the demo');
         // The output streams as appends of "\nline N" (JSON-escaped in the recording).
         await rig.waitFor('\\nline 5"');
         mark('running');
         await finish('Run the demo');
         mark('finished');
         await rig.key('Control+o');
         await rig.settle();
         mark('expanded');
      },
   },

   // A branched session: three turns, /rewind past "Run it", a different follow-up, then /tree
   // with the leaf labeled "explained" and the fork's answer selected.
   'omp-picker-tree': {
      cwd: '/tmp/omp-pickers-tree/omp-demo',
      workspace: '/tmp/omp-pickers-tree',
      title: 'Demo',
      script: () => ({
         'Find where acks are handled': [
            { tools: [{ name: 'grep', args: { i: 'Finding acks', pattern: 'hi', path: '.' } }] },
            { tools: [{ name: 'read', args: { i: 'Reading hello.py', path: 'hello.py' } }] },
            {
               text: 'Acks are handled in `hello.py`:\n\n```python\ndef main():\n    print("hi")\n```\n\n> Frames flow out, acks flow back.\n\nThe protocol is described at https://example.com/tsp.',
            },
         ],
         'Run it': [
            { tools: [{ name: 'bash', args: { i: 'Running hello.py', command: 'python3 hello.py' } }] },
            { text: 'It prints `hi` and exits.' },
         ],
         Thanks: [{ text: 'Anytime.' }],
         'Explain it instead': [
            { text: '`main()` prints a greeting; the `if __name__` guard runs it only when the file is executed directly.' },
         ],
      }),
      setup(cwd) {
         fresh(cwd);
         writeTree(cwd, { 'hello.py': HELLO });
      },
      command: () => '--model demo/demo',
      async drive({ rig, prompt, slash, mark }) {
         await prompt('Find where acks are handled');
         await prompt('Run it');
         await prompt('Thanks');
         // Rewind to before "Run it" (its draft comes back into the composer; clear it).
         await slash('/rewind');
         // Steps, newest last: Anytime., Thanks, It prints…, the bash call, Run it.
         for (let i = 0; i < 4; i++) await rig.key('Up', 300);
         await rig.key('Enter', 600);
         await rig.settle(800);
         await rig.key('Control+u', 300);
         await prompt('Explain it instead');
         // The tree: label the leaf, then select the fork's answer.
         await slash('/tree');
         await rig.key('Shift+l', 600);
         await rig.type('explained');
         await rig.key('Enter', 600);
         await rig.key('Up', 600);
         await rig.key('Up', 600);
         await rig.settle(800);
         mark('tree');
         await rig.key('Escape', 600);
         await rig.settle(800);
      },
   },

   // `omp git` on a scratch repo: staged and unstaged changes (diff.rs's diff shows split), the
   // shortcuts sheet, then the commit composer with a summary typed.
   'omp-app-git': {
      cwd: '/tmp/omp-git-demo',
      workspace: '/tmp/omp-git-demo',
      setup(cwd) {
         fresh(cwd);
         const diff = 'app/tern-surface/src/kinds/diff.rs';
         const lib = 'app/tern-surface/src/lib.rs';
         const surface = 'app/tern/src/view/surface.rs';
         writeTree(cwd, {
            [diff]: DIFF_RS.old,
            [lib]: '//! Native surface kinds and their styles.\n\npub mod kinds;\npub mod style;\n\npub use kinds::Kind;\n',
            [surface]:
               '//! Program surfaces in panes.\n\nuse stencil_surface::View;\n\n/// Columns a split diff needs.\npub const SPLIT_AT: usize = 120;\n\npub fn mount(view: &mut View) {\n    view.sync();\n}\n',
            'README.md': '# stencil\n\nNative surfaces for omp.\n\nRun `just tern` to open Tern.\n',
         });
         git(cwd, 'init', '-q');
         git(cwd, 'checkout', '-q', '-b', 'native-apps');
         git(cwd, 'add', '-A');
         git(cwd, 'commit', '-q', '-m', 'Initial import');
         writeTree(cwd, {
            [diff]: edit(DIFF_RS.old, DIFF_RS.edits),
            [lib]: '//! Native surface kinds and their styles.\n\npub mod kinds;\npub mod style;\n\npub use kinds::Kind;\npub use kinds::diff::Layout;\n',
            'app/tern-surface/styles/omp-apps.css': appsCss(),
            'README.md': '# stencil\n\nNative surfaces for omp: transcript, pickers and screen apps.\n\nRun `just tern` to open Tern.\nRun `omp git` inside it for the native git app.\n',
            [surface]:
               '//! Program surfaces in panes.\n\nuse stencil_surface::View;\n\n/// Columns a split diff needs.\npub const SPLIT_AT: usize = 132;\n\npub fn mount(view: &mut View) {\n    view.sync();\n    view.settle();\n    view.reveal();\n}\n',
            'app/tern/goldens/omp-app-git.txt':
               '# omp git as a native screen app.\nready\n\nsurface-play "goldens/fixtures/omp-app-git.jsonl" until s:2#2\nshot omp-app-git\n\n# The shortcuts sheet.\nsurface-play "goldens/fixtures/omp-app-git.jsonl" from s:2#2 until s:2#3\nshot omp-app-git-help\n',
         });
         git(cwd, 'add', surface, 'app/tern/goldens/omp-app-git.txt');
      },
      command: () => 'git',
      async drive({ rig, mark }) {
         mark('diff');
         await rig.key('?', 600);
         await rig.settle(800);
         mark('help');
         await rig.key('Escape', 600);
         await rig.settle(800);
         await rig.key('c', 600);
         await rig.type('feat(surface): split diffs past 132 cells', 60);
         await rig.settle(800);
         mark('commit');
      },
      async quit(rig) {
         await rig.key('Escape', 600);
         await rig.key('q', 300);
      },
   },

   // `omp setup`: the splash, the Sign in sheet (the selection moved down two providers), the
   // Model sheet, then the demo model saved as the default and the outro.
   'omp-setup': {
      cwd: '/tmp/omp-setup-demo',
      workspace: '/tmp/omp-setup-demo',
      setup(cwd) {
         fresh(cwd);
      },
      command: () => 'setup',
      eager: true,
      async drive({ rig, mark }) {
         mark('splash');
         await rig.key('Enter', 600);
         await rig.settle(800);
         await rig.key('Down');
         await rig.key('Down');
         await rig.settle(800);
         mark('sign-in');
         await rig.key('Escape', 600);
         await rig.settle(800);
         mark('model');
         await rig.key('Enter', 300);
         await rig.waitFor('omp.setup.outro');
         mark('outro');
         await rig.settle(800);
      },
   },
   // A /btw side question after a turn: its note answers under the turn; a click on it points the
   // composer at it, a follow-up answers in the note, Esc points the composer back, × folds it.
   'omp-btw': {
      cwd: '/tmp/omp-btw-demo',
      workspace: '/tmp/omp-btw-demo',
      title: 'Frame queue',
      script: () => ({
         'Why does the frame queue stall on a slow pane?': [
            {
               text: 'Each pane holds **two credits**. The renderer spends one per frame it sends and gets it back when the terminal acks that frame, so a pane that applies frames slowly runs out of credits and its sender waits.\n\nNothing is dropped: new state keeps folding into the next frame while both credits are out, so a burst still lands as one frame once an ack frees a credit.',
            },
         ],
         'Is `Arc<Mutex<Vec<Frame>>>` cheaper than a bounded channel?': [
            {
               text: 'For two producers and one consumer, barely, and it gives up what the channel buys you:\n\n- **Backpressure.** A bounded `flume` channel blocks the sender at the bound; the `Vec` grows until you add your own limit.\n- **Wakeups.** The channel parks the consumer; with the mutex you poll or add a `Condvar`.\n\nKeep the channel: its cost is one atomic and a node per frame.',
            },
         ],
         'Would a pre-push hook catch a std Mutex sneaking in?': [
            {
               text: 'Yes: `clippy.toml` already bans `std::sync::Mutex`, so `just clippy` in a pre-push hook fails on it before CI does.',
            },
         ],
      }),
      setup(cwd) {
         fresh(cwd);
      },
      command: () => '--model demo/demo',
      async drive({ rig, prompt, slash, finish, send, mark }) {
         await prompt('Why does the frame queue stall on a slow pane?');
         const question = 'Is `Arc<Mutex<Vec<Frame>>>` cheaper than a bounded channel?';
         await slash(`/btw ${question}`);
         await finish(question);
         mark('asked');
         await rig.ctl('click', "[data-role='omp.btw.note']");
         await rig.settle(800);
         mark('focused');
         const followUp = 'Would a pre-push hook catch a std Mutex sneaking in?';
         await send(followUp);
         await finish(followUp);
         mark('followup');
         await rig.key('Escape', 300);
         await rig.settle(800);
         mark('back');
         await rig.ctl('hover', "[data-role='omp.btw.note']");
         await rig.ctl('click', "[data-role='omp.btw.note.tool'][title^='Fold']");
         await rig.settle(800);
         mark('folded');
      },
   },

   // /btw follow-up and steer: hovered, a note's head shows Follow up and Steer with this beside copy
   // and ×; Follow up points the composer at the note and the follow-up answers in it; Steer with this
   // then sends both turns to the main chat, which answers them.
   'omp-btw-steer': {
      cwd: '/tmp/omp-btw-steer-demo',
      workspace: '/tmp/omp-btw-steer-demo',
      title: 'Frame queue',
      script: () => ({
         'Why does the frame queue stall on a slow pane?': [
            {
               text: 'Each pane holds **two credits**. The renderer spends one per frame it sends and gets it back when the terminal acks that frame, so a pane that applies frames slowly runs out of credits and its sender waits.',
            },
         ],
         'Is `Arc<Mutex<Vec<Frame>>>` cheaper than a bounded channel?': [
            {
               text: 'For two producers and one consumer, barely, and it gives up backpressure: a bounded `flume` channel blocks the sender at the bound, while the `Vec` grows until you add your own limit.',
            },
         ],
         'Would a pre-push hook catch a std Mutex sneaking in?': [
            {
               text: 'Yes: `clippy.toml` already bans `std::sync::Mutex`, so `just clippy` in a pre-push hook fails on it before CI does.',
            },
         ],
         // The steer quotes the /btw question; the longer key wins over it.
         'Take this /btw side conversation into account:\n\nQ: Is `Arc<Mutex<Vec<Frame>>>` cheaper than a bounded channel?':
            [
               {
                  text: 'Noted: the frame queue keeps its bounded channel, and I will add `just clippy` to the pre-push hook so a `std::sync::Mutex` never lands.',
               },
            ],
      }),
      setup(cwd) {
         fresh(cwd);
      },
      command: () => '--model demo/demo',
      async drive({ rig, prompt, slash, finish, send, mark }) {
         await prompt('Why does the frame queue stall on a slow pane?');
         const question = 'Is `Arc<Mutex<Vec<Frame>>>` cheaper than a bounded channel?';
         await slash(`/btw ${question}`);
         await finish(question);
         await rig.ctl('hover', "[data-role='omp.btw.note.head']");
         await rig.settle(800);
         mark('tools');
         await rig.ctl('click', "[data-role='omp.btw.note.tool'][title^='Follow up']");
         await rig.settle(800);
         mark('reply');
         const followUp = 'Would a pre-push hook catch a std Mutex sneaking in?';
         await send(followUp);
         await finish(followUp);
         mark('followup');
         await rig.ctl('hover', "[data-role='omp.btw.note.head']");
         await rig.ctl('click', "[data-role='omp.btw.note.tool'][title^='Steer']");
         await finish(`Take this /btw side conversation into account:\n\nQ: ${question}`);
         mark('steered');
      },
   },

   // The ask tool's form docked over the composer: the first question (a textarea) open and
   // typed into, Tab onto the radios (the textarea folds to its answer), a pill on the folded
   // checkboxes clicked, Tab onto them; then a click on the folded composer and a draft there (the
   // card warns it would skip the questions), Shift+Tab back to the card, and the draft sent.
   'omp-ask': {
      cwd: '/tmp/omp-ask-demo',
      workspace: '/tmp/omp-ask-demo',
      size: [1315, 912],
      title: 'Credit window',
      script: () => ({
         "Wire credit-based flow control into the session; frames past the window shouldn't just vanish": [
            {
               text: '`ack` now returns the next sequence number, so a peer always knows where it stands. One decision before I wire the flow control into `Session::recv`:',
               tools: [{ name: 'ask', args: { i: 'Asking about replay', html: ASK_FORM } }],
            },
         ],
         "actually, don't park frames at all, just drop them": [{ text: "Got it: frames past the window drop, and the sender's retry after its ack timeout recovers them." }],
      }),
      setup(cwd) {
         fresh(cwd);
      },
      command: () => '--model demo/demo',
      async drive({ rig, send, finish, mark }) {
         await send("Wire credit-based flow control into the session; frames past the window shouldn't just vanish");
         await rig.waitFor('omp.ask.card');
         await rig.settle(800);
         mark('asked');
         await rig.type('the payload and its stream id, until credits come back or the stream resets', 15);
         await rig.settle(800);
         mark('typed');
         await rig.key('Tab', 300);
         await rig.key('Down', 300);
         await rig.settle(800);
         mark('policy');
         await rig.ctl('click', "[data-role='omp.ask.pill']");
         await rig.settle(800);
         mark('picked');
         await rig.key('Tab', 300);
         await rig.settle(800);
         mark('tests');
         await rig.ctl('click', '.sf-caption');
         await rig.type("actually, don't park frames at all, just drop them", 15);
         await rig.settle(800);
         mark('skip');
         await rig.key('Shift+Tab', 300);
         await rig.settle(800);
         mark('back');
         await rig.ctl('click', '.sf-caption');
         await rig.key('Enter', 300);
         await finish("actually, don't park frames at all, just drop them");
         mark('sent');
      },
   },

   // The ask tool's swipe deck (`<booldeck>`): four review findings as cards (a Mermaid diagram, an
   // inline SVG, bullets, words alone). → keeps the first, ← drops the second, the third is
   // thrown right by the pointer, S skips the last; then the done panel, and Enter sends.
   'omp-ask-swipe': {
      cwd: '/tmp/omp-ask-swipe-demo',
      workspace: '/tmp/omp-ask-swipe-demo',
      size: [1315, 912],
      title: 'Review triage',
      script: () => ({
         'Triage the review findings for this PR': [
            { text: 'Four findings came back from review.', tools: [{ name: 'ask', args: { i: 'Triaging findings', html: DECK } }] },
            { text: 'Fixing the N+1 query and the flaky upload test; the badge lag waits for its own PR.' },
         ],
      }),
      setup(cwd) {
         fresh(cwd);
      },
      command: () => '--model demo/demo',
      async drive({ rig, send, finish, mark }) {
         await send('Triage the review findings for this PR');
         await rig.waitFor('omp.ask.card');
         await rig.settle(800);
         mark('deck');
         await rig.key('Right', 300);
         await rig.settle(800);
         mark('fixed');
         await rig.key('Left', 300);
         await rig.settle(800);
         mark('ignored');
         // The pointer throws the third card right: a drag well past the threshold, released.
         const [x, y] = await middle(rig, "[data-role='omp.swipe.card']");
         await rig.ctl('down', String(x), String(y));
         for (const dx of [20, 60, 120, 200, 280]) await rig.ctl('move', String(x + dx), String(y + dx / 10));
         await rig.ctl('up', String(x + 280), String(y + 28));
         await rig.settle(800);
         mark('thrown');
         await rig.key('s', 300);
         await rig.settle(800);
         mark('done');
         await rig.key('Enter', 300);
         await finish('Triage the review findings for this PR');
         mark('sent');
      },
   },

   // A real research turn resumed (--session / OMP_CHAT_SESSION): searches, reads, thoughts and
   // a long answer, idle, at the size the omp-chat goldens use.
   'omp-chat': {
      cwd: ROOT,
      size: [1315, 912],
      // So omp restores the session's model (Opus 5.5) instead of falling back; nothing is sent.
      env: { ANTHROPIC_API_KEY: 'placeholder-no-requests' },
      setup(_cwd, scratch, home) {
         if (!session) throw new Error('omp-chat resumes a session: pass --session FILE or set OMP_CHAT_SESSION');
         const turn = firstTurn(readFileSync(session, 'utf8'));
         writeFileSync(join(scratch, 'session.jsonl'), turn);
         copyBlobs(turn, home);
      },
      command: scratch => `--resume ${join(scratch, 'session.jsonl')}`,
      async drive({ rig, mark }) {
         await rig.settle(2000);
         mark('idle');
      },
   },
};

/**
 * A session file (JSONL entries) cut after its first turn: through the first assistant
 * message after the first user message that answers in text without calling a tool.
 */
function firstTurn(text: string) {
   const lines = text.split('\n').filter(line => line.trim() !== '');
   let asked = false;
   for (const [i, line] of lines.entries()) {
      const entry = JSON.parse(line) as { type?: string; message?: { role?: string; content?: unknown } };
      if (entry.type !== 'message' || !entry.message) continue;
      if (entry.message.role === 'user') asked = true;
      if (!asked || entry.message.role !== 'assistant' || !Array.isArray(entry.message.content)) continue;
      const parts = entry.message.content as { type?: string }[];
      if (parts.some(part => part.type === 'text') && !parts.some(part => part.type === 'toolCall')) {
         return `${lines.slice(0, i + 1).join('\n')}\n`;
      }
   }
   throw new Error(`${session}: no finished first turn`);
}

const version = Bun.spawnSync([...omp.split(' '), '--version']).stdout.toString().trim();
console.log(`${omp}: ${version || 'not found'}`);
for (const name of names.length > 0 ? names : Object.keys(recipes)) {
   if (name === 'omp-chat' && names.length === 0 && !session) {
      console.log('omp-chat: skipped (no --session / OMP_CHAT_SESSION)');
      continue;
   }
   const recipe = recipes[name];
   if (!recipe) throw new Error(`no recipe ${name} (have ${Object.keys(recipes).join(', ')})`);
   const { text, marks } = await record(name, recipe, { bin, omp, keep });
   const out = join(FIXTURES, `${name}.jsonl`);
   writeFileSync(out, text);
   const frames = text.split('\n').filter(line => line.includes('"verb":"f"')).length;
   const noted = marks.map(([label, frame]) => `${label} ${frame}`).join(', ');
   console.log(`${name}: ${frames} frames → ${out}${noted ? `\n   ${noted}` : ''}`);
}
if (!keep) rmSync(SCRATCH, { recursive: true, force: true });
