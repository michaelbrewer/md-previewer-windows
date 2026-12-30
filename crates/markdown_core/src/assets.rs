/// JavaScript runner injected via WebView2 `AddScriptToExecuteOnDocumentCreated` after `mermaid.min.js`.
/// Posts `{ type: "mdReady", generation }` via `window.chrome.webview.postMessage` so the host
/// can ignore stale notifications from superseded loads.
pub fn mermaid_init_script(generation: u64) -> String {
    format!(
        r#"(async () => {{
    const notify = () => {{
        try {{
            window.chrome?.webview?.postMessage({{ type: 'mdReady', generation: '{generation}' }});
        }} catch (_) {{}}
    }};
    if (typeof globalThis.mermaid !== 'undefined') {{
        try {{ globalThis.mermaid.initialize({{ startOnLoad: false, securityLevel: 'strict' }}); }} catch (_) {{}}
    }}
    const run = async () => {{
        try {{
            const nodes = Array.from(document.querySelectorAll('pre.mermaid'));
            if (!nodes.length || typeof globalThis.mermaid === 'undefined') {{
                return;
            }}
            nodes.forEach((el) => {{
                el.dataset.mermaidSource = el.textContent || '';
            }});
            const media = window.matchMedia('(prefers-color-scheme: dark)');
            const renderAll = async (isDark) => {{
                globalThis.mermaid.initialize({{
                    startOnLoad: false,
                    securityLevel: 'strict',
                    theme: isDark ? 'dark' : 'default',
                    fontFamily: '"Segoe UI Variable", "Segoe UI", system-ui, sans-serif',
                    flowchart: {{ useMaxWidth: true, htmlLabels: true }}
                }});
                for (let i = 0; i < nodes.length; i++) {{
                    const el = nodes[i];
                    const source = el.dataset.mermaidSource || '';
                    try {{
                        const {{ svg }} = await globalThis.mermaid.render('mmd-' + i + '-' + Date.now(), source);
                        el.innerHTML = svg;
                    }} catch (_) {{
                        el.textContent = source;
                        el.classList.add('mermaid-error');
                    }}
                }}
            }};
            await renderAll(media.matches);
            media.addEventListener('change', (e) => {{ renderAll(e.matches); }});
        }} finally {{
            notify();
        }}
    }};
    if (document.readyState === 'loading') {{
        document.addEventListener('DOMContentLoaded', run, {{ once: true }});
    }} else {{
        await run();
    }}
}})();"#
    )
}

/// JavaScript runner injected after `highlight.min.js`.
/// Registers Terraform/HCL and Dockerfile grammars, adds common aliases, and highlights labeled code blocks.
pub fn highlight_init_script() -> &'static str {
    r#"(() => {
    const run = () => {
        const hljs = globalThis.hljs;
        if (!hljs) return;

        hljs.registerLanguage('terraform', (h) => {
            const INTERP = {
                className: 'subst',
                begin: '\\$\\{',
                end: '\\}',
                keywords: { literal: 'true false null' }
            };
            const STR = {
                className: 'string',
                begin: '"',
                end: '"',
                contains: [h.BACKSLASH_ESCAPE, INTERP]
            };
            const HEREDOC = {
                className: 'string',
                begin: '<<-?\\s*([A-Za-z_][A-Za-z0-9_]*)',
                end: '^\\s*[A-Za-z_][A-Za-z0-9_]*$',
                contains: [INTERP]
            };
            return {
                name: 'Terraform',
                aliases: ['tf', 'hcl', 'tfvars'],
                keywords: {
                    keyword: 'resource data variable output provider locals module terraform backend lifecycle dynamic provisioner connection moved import removed check assert for in if',
                    literal: 'true false null',
                    type: 'string number bool list set map object tuple any'
                },
                contains: [
                    h.COMMENT('#', '$'),
                    h.COMMENT('//', '$'),
                    h.C_BLOCK_COMMENT_MODE,
                    HEREDOC,
                    STR,
                    h.C_NUMBER_MODE,
                    { className: 'attr', begin: '\\b[A-Za-z_][A-Za-z0-9_-]*(?=\\s*=[^=])' },
                    { className: 'title.function', begin: '\\b[A-Za-z_][A-Za-z0-9_]*(?=\\()' }
                ]
            };
        });

        hljs.registerLanguage('dockerfile', (h) => ({
            name: 'Dockerfile',
            aliases: ['docker'],
            case_insensitive: true,
            keywords: {
                keyword: 'from maintainer run cmd label expose env add copy entrypoint volume user workdir arg onbuild stopsignal healthcheck shell'
            },
            contains: [h.HASH_COMMENT_MODE, h.APOS_STRING_MODE, h.QUOTE_STRING_MODE, h.NUMBER_MODE]
        }));

        const aliases = {
            zsh: 'bash',
            sh: 'bash',
            tsx: 'typescript',
            jsx: 'javascript',
            toml: 'ini',
            env: 'ini',
            yml: 'yaml',
            txt: 'plaintext',
            text: 'plaintext',
            'c#': 'csharp',
            'c++': 'cpp',
            'obj-c': 'objectivec',
            ps1: 'powershell',
            pwsh: 'powershell'
        };

        document.querySelectorAll('pre code[class*="language-"]').forEach((el) => {
            const match = el.className.match(/language-([^\s]+)/);
            if (!match) return;
            const raw = match[1].toLowerCase();
            const lang = aliases[raw] || raw;
            if (!hljs.getLanguage(lang)) return;
            el.className = 'language-' + lang;
            hljs.highlightElement(el);
        });
    };
    if (document.readyState === 'loading') {
        document.addEventListener('DOMContentLoaded', run, { once: true });
    } else {
        run();
    }
})();"#
}

/// Event-delegated copy handler for `.copy-btn` buttons inside `.code-block`.
/// Routes clipboard writes through the native Win32 host (`mdCopy`).
pub fn copy_code_script() -> &'static str {
    r#"(() => {
    document.addEventListener('click', (event) => {
        const btn = event.target?.closest?.('button.copy-btn');
        if (!btn) return;
        const code = btn.closest('.code-block')?.querySelector('pre code');
        if (!code) return;
        const text = code.textContent || '';
        try {
            window.chrome?.webview?.postMessage({ type: 'mdCopy', text });
            btn.textContent = 'Copied';
            btn.classList.add('is-copied');
            clearTimeout(btn._copyTimer);
            btn._copyTimer = setTimeout(() => {
                btn.textContent = 'Copy';
                btn.classList.remove('is-copied');
            }, 1400);
        } catch (_) {}
    });
})();"#
}

/// Handles the in-preview Back button and `Alt+Left` / `Ctrl+[` shortcuts when viewing a linked
/// local Markdown file. Never intercepts plain arrow keys, Space, or Esc so File Explorer
/// navigation remains native.
pub fn nav_back_script() -> &'static str {
    r#"(() => {
    const goBack = () => {
        try { window.chrome?.webview?.postMessage({ type: 'mdBack' }); } catch (_) {}
    };
    const bind = () => {
        document.querySelector('button.nav-back')?.addEventListener('click', goBack);
    };
    if (document.readyState === 'loading') {
        document.addEventListener('DOMContentLoaded', bind, { once: true });
    } else {
        bind();
    }
    document.addEventListener('keydown', (e) => {
        const isAltLeft = e.altKey && !e.ctrlKey && !e.metaKey && !e.shiftKey && e.key === 'ArrowLeft';
        const isCtrlBracket = e.ctrlKey && !e.altKey && !e.metaKey && !e.shiftKey && e.key === '[';
        if (isAltLeft || isCtrlBracket) {
            e.preventDefault();
            goBack();
        }
    });
})();"#
}

/// GitHub-inspired Light & Dark stylesheet tuned for Windows 11 typography.
pub const STYLESHEET: &str = r#":root {
    color-scheme: light dark;
    --bg: #ffffff;
    --fg: #1f2328;
    --fg-muted: #59636e;
    --border: #d1d9e0;
    --border-subtle: #e5eaee;
    --surface: #f6f8fa;
    --code-bg: rgba(129, 139, 152, 0.14);
    --link: #0969da;
    --note: #0969da;
    --tip: #1a7f37;
    --important: #8250df;
    --warning: #9a6700;
    --caution: #cf222e;
    --hl-keyword: #cf222e;
    --hl-entity: #6639ba;
    --hl-constant: #0550ae;
    --hl-string: #0a3069;
    --hl-variable: #953800;
    --hl-comment: #57606a;
    --hl-tag: #116329;
    --hl-add-fg: #116329;
    --hl-add-bg: #dafbe1;
    --hl-del-fg: #82071e;
    --hl-del-bg: #ffebe9;
}

@media (prefers-color-scheme: dark) {
    :root {
        --bg: #1c1e22;
        --fg: #e6edf3;
        --fg-muted: #9198a1;
        --border: #3d444d;
        --border-subtle: #2b313a;
        --surface: #252930;
        --code-bg: rgba(145, 152, 161, 0.18);
        --link: #4493f8;
        --note: #4493f8;
        --tip: #3fb950;
        --important: #ab7df8;
        --warning: #d29922;
        --caution: #f85149;
        --hl-keyword: #ff7b72;
        --hl-entity: #d2a8ff;
        --hl-constant: #79c0ff;
        --hl-string: #a5d6ff;
        --hl-variable: #ffa657;
        --hl-comment: #8b949e;
        --hl-tag: #7ee787;
        --hl-add-fg: #aff5b4;
        --hl-add-bg: #033a16;
        --hl-del-fg: #ffdcd7;
        --hl-del-bg: #67060c;
    }
}

* { box-sizing: border-box; }

html, body {
    margin: 0;
    padding: 0;
    background: var(--bg);
    color: var(--fg);
    font-family: "Segoe UI Variable", "Segoe UI", system-ui, -apple-system, sans-serif;
    font-size: 15px;
    line-height: 1.65;
    -webkit-font-smoothing: antialiased;
}

.markdown-body {
    max-width: 960px;
    margin: 0 auto;
    padding: 32px 36px 72px;
    word-wrap: break-word;
}

body.has-nav-bar .markdown-body {
    padding-top: 22px;
}

.nav-bar {
    position: sticky;
    top: 0;
    z-index: 20;
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 9px 16px;
    background: var(--surface);
    border-bottom: 1px solid var(--border-subtle);
    font-size: 13px;
}

.nav-back {
    appearance: none;
    border: 1px solid var(--border);
    background: var(--bg);
    color: var(--fg);
    font: inherit;
    font-weight: 500;
    padding: 3px 10px;
    border-radius: 6px;
    cursor: pointer;
}
.nav-back:hover { border-color: var(--fg-muted); }

.nav-title {
    color: var(--fg-muted);
    font-family: "Cascadia Code", "Cascadia Mono", Consolas, ui-monospace, monospace;
    font-size: 12px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
}

.markdown-body > *:first-child { margin-top: 0; }
body.has-nav-bar [id] { scroll-margin-top: 52px; }

h1, h2, h3, h4, h5, h6 {
    font-family: "Segoe UI Variable Display", "Segoe UI Variable", "Segoe UI", system-ui, sans-serif;
    font-weight: 600;
    line-height: 1.25;
    margin-top: 1.5em;
    margin-bottom: 0.6em;
    letter-spacing: -0.01em;
}

h1 { font-size: 2em; padding-bottom: 0.3em; border-bottom: 1px solid var(--border-subtle); }
h2 { font-size: 1.5em; padding-bottom: 0.25em; border-bottom: 1px solid var(--border-subtle); }
h3 { font-size: 1.25em; }
h4 { font-size: 1.05em; }
h5 { font-size: 0.92em; color: var(--fg-muted); }
h6 { font-size: 0.85em; color: var(--fg-muted); }

.anchor {
    margin-left: 0.35em;
    color: var(--fg-muted);
    opacity: 0;
    text-decoration: none;
    font-weight: 400;
    transition: opacity 0.12s ease;
}
h1:hover .anchor, h2:hover .anchor, h3:hover .anchor,
h4:hover .anchor, h5:hover .anchor, h6:hover .anchor,
.anchor:focus {
    opacity: 0.7;
    text-decoration: none;
}

p { margin: 0 0 1em; }

.align-left { text-align: left; }
.align-center { text-align: center; }
.align-right { text-align: right; }

a[href] { color: var(--link); text-decoration: none; }
a[href]:hover { text-decoration: underline; }

hr {
    border: 0;
    height: 1px;
    background: var(--border);
    margin: 1.8em 0;
}

kbd {
    display: inline-block;
    padding: 2px 6px;
    font-family: "Cascadia Code", "Cascadia Mono", Consolas, ui-monospace, monospace;
    font-size: 0.8em;
    line-height: 1.2;
    color: var(--fg);
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 5px;
    box-shadow: inset 0 -1px 0 var(--border);
    vertical-align: middle;
}

details {
    margin: 0 0 1.1em;
    padding: 10px 14px;
    background: var(--surface);
    border: 1px solid var(--border-subtle);
    border-radius: 8px;
}
details > summary {
    cursor: pointer;
    font-weight: 600;
    user-select: none;
}
details[open] > summary {
    margin-bottom: 0.65em;
}

details.toc {
    margin: 0 0 1.5em;
    font-size: 0.92em;
}
details.toc summary {
    color: var(--fg-muted);
    font-size: 0.9em;
}
details.toc ul {
    list-style: none;
    margin: 0;
    padding: 0;
}
details.toc li { margin: 0.2em 0; }
details.toc li.toc-d0 { padding-left: 0; font-weight: 500; }
details.toc li.toc-d1 { padding-left: 1.1em; }
details.toc li.toc-d2 { padding-left: 2.2em; font-size: 0.95em; }
details.toc li.toc-d3 { padding-left: 3.3em; font-size: 0.92em; }

ul, ol { margin: 0 0 1em; padding-left: 1.75em; }
li { margin: 0.25em 0; }
li > p { margin: 0.25em 0; }
ul.task-list, ol.task-list { list-style: none; padding-left: 0.15em; }
ul.task-list ul.task-list, ol.task-list ul.task-list, ul.task-list ol.task-list {
    padding-left: 1.65em;
    margin-top: 0.3em;
    margin-bottom: 0.3em;
}
li.task-list-item { margin: 0.35em 0; }
.task-row {
    display: inline-flex;
    align-items: flex-start;
    gap: 0.55em;
}
.task-row input[type="checkbox"] {
    margin: 0.3em 0 0;
    width: 15px;
    height: 15px;
    accent-color: var(--link);
    flex-shrink: 0;
}
li.task-list-item.is-checked > .task-row .task-text {
    color: var(--fg-muted);
    text-decoration: line-through;
}

blockquote {
    margin: 0 0 1em;
    padding: 0.2em 1em;
    color: var(--fg-muted);
    border-left: 3.5px solid var(--border);
}
blockquote > :last-child { margin-bottom: 0; }

.callout {
    margin: 0 0 1.1em;
    padding: 0.75em 1em;
    border-radius: 6px;
    border-left: 4px solid var(--note);
    background: var(--surface);
}
.callout > :last-child { margin-bottom: 0; }
.callout-title {
    font-weight: 600;
    font-size: 0.88em;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    margin-bottom: 0.35em;
    color: var(--note);
}
.callout-note { border-left-color: var(--note); }
.callout-note .callout-title { color: var(--note); }
.callout-tip { border-left-color: var(--tip); }
.callout-tip .callout-title { color: var(--tip); }
.callout-important { border-left-color: var(--important); }
.callout-important .callout-title { color: var(--important); }
.callout-warning { border-left-color: var(--warning); }
.callout-warning .callout-title { color: var(--warning); }
.callout-caution { border-left-color: var(--caution); }
.callout-caution .callout-title { color: var(--caution); }

code {
    font-family: "Cascadia Code", "Cascadia Mono", Consolas, ui-monospace, monospace;
    font-size: 0.88em;
    background: var(--code-bg);
    padding: 0.16em 0.4em;
    border-radius: 5px;
}

.code-block {
    position: relative;
    margin: 0 0 1.1em;
}

.code-toolbar {
    position: absolute;
    top: 6px;
    right: 8px;
    display: inline-flex;
    align-items: center;
    gap: 6px;
    z-index: 2;
}

.code-lang {
    font-family: "Cascadia Code", "Cascadia Mono", Consolas, ui-monospace, monospace;
    font-size: 11px;
    color: var(--fg-muted);
    text-transform: lowercase;
    user-select: none;
}

.copy-btn {
    appearance: none;
    border: 1px solid var(--border);
    background: var(--bg);
    color: var(--fg-muted);
    font-family: "Segoe UI Variable", "Segoe UI", system-ui, sans-serif;
    font-size: 11px;
    font-weight: 500;
    padding: 2px 8px;
    border-radius: 5px;
    cursor: pointer;
    opacity: 0;
    transition: opacity 0.12s ease, color 0.12s ease, border-color 0.12s ease;
}
.code-block:hover .copy-btn,
.copy-btn:focus,
.copy-btn.is-copied {
    opacity: 1;
}
.copy-btn:hover {
    color: var(--fg);
    border-color: var(--fg-muted);
}
.copy-btn.is-copied {
    color: var(--tip);
    border-color: var(--tip);
}

pre {
    margin: 0 0 1.1em;
    padding: 14px 16px;
    background: var(--surface);
    border: 1px solid var(--border-subtle);
    border-radius: 8px;
    overflow-x: auto;
    line-height: 1.5;
}
.code-block pre { margin: 0; padding-top: 28px; }
pre code {
    background: transparent;
    padding: 0;
    border-radius: 0;
    font-size: 13px;
}
.hljs { color: var(--fg); background: transparent; }
.hljs-doctag, .hljs-keyword, .hljs-meta .hljs-keyword,
.hljs-template-tag, .hljs-template-variable, .hljs-type,
.hljs-variable.language_ { color: var(--hl-keyword); }
.hljs-title, .hljs-title.class_, .hljs-title.class_.inherited__,
.hljs-title.function_ { color: var(--hl-entity); }
.hljs-attr, .hljs-attribute, .hljs-literal, .hljs-meta, .hljs-number,
.hljs-operator, .hljs-variable, .hljs-selector-attr,
.hljs-selector-class, .hljs-selector-id { color: var(--hl-constant); }
.hljs-regexp, .hljs-string, .hljs-meta .hljs-string { color: var(--hl-string); }
.hljs-built_in, .hljs-symbol { color: var(--hl-variable); }
.hljs-comment, .hljs-code, .hljs-formula { color: var(--hl-comment); }
.hljs-name, .hljs-quote, .hljs-selector-tag, .hljs-selector-pseudo { color: var(--hl-tag); }
.hljs-subst { color: var(--fg); }
.hljs-section { color: var(--hl-constant); font-weight: 600; }
.hljs-emphasis { font-style: italic; }
.hljs-strong { font-weight: 600; }
.hljs-addition { color: var(--hl-add-fg); background: var(--hl-add-bg); }
.hljs-deletion { color: var(--hl-del-fg); background: var(--hl-del-bg); }

.mermaid-wrap {
    margin: 0 0 1.25em;
    padding: 18px 16px;
    background: var(--surface);
    border: 1px solid var(--border-subtle);
    border-radius: 10px;
    overflow-x: auto;
    text-align: center;
}
.mermaid-wrap pre.mermaid {
    margin: 0;
    padding: 0;
    border: none;
    background: transparent;
    overflow: visible;
    text-align: center;
}
.mermaid-wrap pre.mermaid.mermaid-error {
    text-align: left;
    white-space: pre-wrap;
}
.mermaid-wrap svg {
    max-width: 100%;
    height: auto;
}

.table-wrap {
    overflow-x: auto;
    margin: 0 0 1.2em;
}

table {
    border-collapse: collapse;
    width: 100%;
    font-size: 0.94em;
}

th, td {
    padding: 8px 12px;
    border: 1px solid var(--border);
    text-align: left;
}

thead th {
    background: var(--surface);
    font-weight: 600;
}

tbody tr:nth-child(2n) {
    background: color-mix(in srgb, var(--surface) 55%, transparent);
}

img {
    max-width: 100%;
    height: auto;
    border-radius: 6px;
}

.img-placeholder {
    display: inline-flex;
    align-items: center;
    gap: 0.4em;
    padding: 4px 10px;
    margin: 2px 0;
    font-size: 0.85em;
    color: var(--fg-muted);
    background: var(--surface);
    border: 1px dashed var(--border);
    border-radius: 6px;
}
.img-placeholder::before {
    content: "\1F5BC";
    font-size: 0.95em;
}

.front-matter {
    margin: 0 0 1.5em;
    padding: 10px 14px;
    background: var(--surface);
    border: 1px solid var(--border-subtle);
    border-radius: 8px;
    font-size: 0.88em;
}
.front-matter table { width: auto; }
.front-matter th, .front-matter td {
    border: none;
    padding: 2px 12px 2px 0;
    background: transparent !important;
}
.front-matter th {
    color: var(--fg-muted);
    font-weight: 600;
    white-space: nowrap;
}
"#;
