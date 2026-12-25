# Icon Licenses and Provenance

All SVG icons under `assets/icons/` are sourced from two MIT-licensed open-source icon collections and normalized to a uniform `24x24` canvas (`width="24" height="24" viewBox="0 0 24 24"`) for consistent rendering across GPUI and macOS native menus (`resvg`).

## Upstream Sources

1. **Tabler Icons (`@tabler/icons@3.60.0`)** — 48 UI icons (`assets/icons/ui/*.svg`) + 2 Shell prompt layer icons (`assets/icons/shell-chevron.svg`, `assets/icons/shell-cursor.svg`)
   - Homepage: https://tabler.io/icons
   - Repository: https://github.com/tabler/tabler-icons
   - License: MIT (`Copyright (c) 2020-2026 Paweł Kuna`)
   - Normalization: removed HTML `class` attribute and invisible `M0 0h24v24H0z` bounding spacer; preserved original paths and `stroke-width="2"`; split `outline/terminal.svg`'s two native paths into `shell-chevron.svg` (`>`) and `shell-cursor.svg` (`_`) for dual-tone GPUI layering.

2. **Lobe Icons (`@lobehub/icons-static-svg@1.107.0`)** — 5 AI Agent brand icons (`assets/icons/agy.svg`, `assets/icons/claude.svg`, `assets/icons/codex.svg`, `assets/icons/codebuddy.svg`, `assets/icons/grok.svg`)
   - Homepage: https://lobehub.com/icons
   - Repository: https://github.com/lobehub/lobe-icons
   - License: MIT (`Copyright (c) LobeHub`)
   - Normalization: replaced `width="1em" height="1em"` and inline CSS `style="flex:none;line-height:1"` with explicit `width="24" height="24"` matching `viewBox="0 0 24 24"`; preserved original vector paths.
   - Trademark note: third-party product/brand marks remain the trademarks of their respective owners (Google, Anthropic, OpenAI, Tencent, xAI).

## Icon Mapping Table

### UI Icons (`assets/icons/ui/*.svg` ← `@tabler/icons@3.60.0`)

| Project Path | Upstream File | Semantic Role |
|---|---|---|
| `ui/alert.svg` | `icons/outline/alert-triangle.svg` | Warning / alert banner & modal |
| `ui/bell.svg` | `icons/outline/bell.svg` | Notifications / attention jump |
| `ui/check.svg` | `icons/outline/check.svg` | Checkmark / confirmed / active |
| `ui/chevron-down.svg` | `icons/outline/chevron-down.svg` | Expanded / dropdown chevron |
| `ui/chevron-left.svg` | `icons/outline/chevron-left.svg` | Back / previous session chevron |
| `ui/chevron-right.svg` | `icons/outline/chevron-right.svg` | Collapsed / forward chevron |
| `ui/code.svg` | `icons/outline/code.svg` | Source code file icon |
| `ui/coins.svg` | `icons/outline/coin.svg` | Dashboard cost / spend metric |
| `ui/command.svg` | `icons/outline/command.svg` | Command Palette (`⌘`) |
| `ui/copy.svg` | `icons/outline/copy.svg` | Copy to clipboard |
| `ui/corner-down-left.svg` | `icons/outline/corner-down-left.svg` | Return / enter / jump |
| `ui/doc-text.svg` | `icons/outline/file-text.svg` | Plain text / log file |
| `ui/eye-off.svg` | `icons/outline/eye-off.svg` | Hide hidden files toggle (unselected) |
| `ui/eye.svg` | `icons/outline/eye.svg` | Preview / show hidden files |
| `ui/file-archive.svg` | `icons/outline/archive.svg` | Archive file (`.zip`, `.tar`, `.dmg`) |
| `ui/file-audio.svg` | `icons/outline/music.svg` | Audio file (`.mp3`, `.wav`, `.flac`) |
| `ui/file-config.svg` | `icons/outline/settings.svg` | Config file (`.toml`, `.yaml`, `.env`) |
| `ui/file-database.svg` | `icons/outline/database.svg` | Database file (`.db`, `.sqlite`, `.sql`) |
| `ui/file-font.svg` | `icons/outline/typography.svg` | Font file (`.ttf`, `.otf`, `.woff2`) |
| `ui/file-json.svg` | `icons/outline/braces.svg` | JSON file (`.json`, `.jsonl`) |
| `ui/file-lock.svg` | `icons/outline/lock.svg` | Lockfile (`Cargo.lock`, `*.lock`) |
| `ui/file-markdown.svg` | `icons/outline/markdown.svg` | Markdown file (`.md`, `.mdx`) |
| `ui/file-pdf.svg` | `icons/outline/file-type-pdf.svg` | PDF document (`.pdf`) |
| `ui/file-slides.svg` | `icons/outline/presentation.svg` | Slides (`.pptx`, `.ppt`, `.key`) |
| `ui/file-style.svg` | `icons/outline/palette.svg` | Stylesheet (`.css`, `.scss`, `.less`) |
| `ui/file-table.svg` | `icons/outline/table.svg` | Tabular data (`.csv`, `.tsv`, `.xlsx`) |
| `ui/file-vector.svg` | `icons/outline/vector-bezier.svg` | Vector file (`.svg`, `.ai`, `.eps`) |
| `ui/file-video.svg` | `icons/outline/video.svg` | Video file (`.mp4`, `.mov`, `.webm`) |
| `ui/folder.svg` | `icons/outline/folder.svg` | Closed directory / project |
| `ui/folder-open.svg` | `icons/outline/folder-open.svg` | Expanded directory / open folder |
| `ui/gauge.svg` | `icons/outline/gauge.svg` | Telemetry / throughput gauge |
| `ui/git-branch.svg` | `icons/outline/git-branch.svg` | Git branch / worktree / fork |
| `ui/globe.svg` | `icons/outline/world.svg` | Web / HTML / language |
| `ui/grid-2x2.svg` | `icons/outline/layout-grid.svg` | Dashboard / overview grid |
| `ui/history.svg` | `icons/outline/history.svg` | Prompt history / recent |
| `ui/info.svg` | `icons/outline/info-circle.svg` | Info / about |
| `ui/layers.svg` | `icons/outline/stack-2.svg` | Matrix / sessions / agents layers |
| `ui/photo.svg` | `icons/outline/photo.svg` | Image file (`.png`, `.jpg`, `.webp`, `.icns`) |
| `ui/pin.svg` | `icons/outline/pin.svg` | Unpinned project action |
| `ui/pin-fill.svg` | `icons/filled/pin.svg` | Pinned project active state |
| `ui/plus.svg` | `icons/outline/plus.svg` | Add / new / zoom in |
| `ui/refresh.svg` | `icons/outline/refresh.svg` | Refresh / reload / check updates |
| `ui/review-deck.svg` | `icons/outline/layout-columns.svg` | Project Deck / split review pane |
| `ui/search.svg` | `icons/outline/search.svg` | Search / find |
| `ui/sidebar-left.svg` | `icons/outline/layout-sidebar.svg` | Toggle left sidebar / compact rail |
| `ui/sliders.svg` | `icons/outline/adjustments-horizontal.svg` | Settings / preferences / controls |
| `ui/sparkles.svg` | `icons/outline/sparkles.svg` | Appearance / highlights |
| `ui/xmark.svg` | `icons/outline/x.svg` | Close / dismiss / clear |

### Shell Prompt Layers (`assets/icons/shell-*.svg` ← `@tabler/icons@3.60.0`)

| Project Path | Upstream File | Semantic Role |
|---|---|---|
| `shell-chevron.svg` | `icons/outline/terminal.svg` (path 1) | Shell prompt chevron (`>`) |
| `shell-cursor.svg` | `icons/outline/terminal.svg` (path 2) | Shell prompt cursor (`_`) |

### AI Agent Brand Marks (`assets/icons/*.svg` ← `@lobehub/icons-static-svg@1.107.0`)

| Project Path | Upstream File | Semantic Role |
|---|---|---|
| `agy.svg` | `icons/antigravity.svg` | Google Antigravity |
| `claude.svg` | `icons/claude-color.svg` | Anthropic Claude |
| `codex.svg` | `icons/codex.svg` | OpenAI Codex |
| `codebuddy.svg` | `icons/codebuddy.svg` | Tencent CodeBuddy |
| `grok.svg` | `icons/grok.svg` | xAI Grok |

## License Texts

### MIT License — Tabler Icons

```text
MIT License

Copyright (c) 2020-2026 Paweł Kuna

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

### MIT License — Lobe Icons

```text
MIT License

Copyright (c) LobeHub

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
