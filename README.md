# Quick Write for Tern

Hold a key anywhere in Windows, say what you want written, and let [omp](https://github.com/can1357/oh-my-pi) write it at your cursor — in any app, including terminals.

A [Tern](https://docs.stencil.so/tern) plugin in the spirit of the Claude desktop app's *quick write*: speech-to-text, a screenshot of the window you're in, and a full omp agent that can research your project, your memory or the web before drafting the text. You review the draft in a small overlay and insert it with Enter.

## What it does

| Hold | Then | Result |
| --- | --- | --- |
| **Right Ctrl** | say a request: *"reply that Thursday works but ask for 2pm"*, *"a two-sentence description of this crate for the README"* | omp looks at a screenshot of the current window (and researches if needed), then shows a draft: **Enter** inserts, **Esc** discards, ✎ edits |
| **Right Ctrl + Shift** | dictate | your words, cleaned up (punctuation, filler words, self-corrections), inserted directly |

- **Select text first** and ask to rewrite it ("make this friendlier"): the draft replaces the selection.
- **In Tern**, text goes into the focused pane (shell prompt or omp composer) as one line, and requests get the pane's program, working folder, selection and visible output as context.
- **Project-aware**: requests include the working folder of Tern's focused pane, so "describe what this project does" works from any app.
- While omp works, the overlay shows what it's doing ("Reading Cargo.toml…", "Checking memory…"); **Esc** cancels.

## Requirements

- Windows 10 or 11
- [Tern](https://docs.stencil.so/tern) 0.9.60 or newer
- [omp](https://github.com/can1357/oh-my-pi) on `PATH` with speech-to-text enabled (`stt.enabled: true`, model via `omp setup speech`) and a configured model whose role accepts images (default: the `smol` role)
- [Rust](https://rustup.rs) (stable) to build the helper

## Build and install

```powershell
git clone <this repo> tern-quickwrite
cd tern-quickwrite
.\build.ps1                 # builds helper/ and copies it to plugin\bin\
tern plugin link .\plugin   # load the plugin from this checkout
```

`tern plugin list` should show `quickwrite … ready`. The plugin starts the helper as soon as a Tern window loads it. Run `build.ps1` again after changing the helper; it stops the running helper and the plugin restarts it from the new binary.

## Settings

Command palette → **Quick Write: Settings**:

- **Shortcut** — Right Ctrl (default), Caps Lock, Scroll Lock, Pause, the Menu key, or F13–F24 (handy for a mouse button or macro key mapped to one). Keys other than Right Ctrl are taken over entirely while Quick Write runs.
- **Model** — an omp role (`smol`, `default`, `slow`, `vision`, `tiny`) or any model that reads images.
- **Restart helper**.

## How it works

```mermaid
flowchart LR
  K[hold key] --> H[quickwrite-helper.exe<br/>keyboard hook · overlay · screenshot]
  H -->|dictation_start / stop| O[omp --mode rpc<br/>speech-to-text · agent]
  H -->|prompt + screenshot| O
  O -->|draft| H
  H -->|Ctrl+V| A[focused app]
  H <-->|stdin/stdout| P[Tern plugin<br/>window.luau]
  P -->|cx:run| T[Tern pane]
```

- `plugin/` — the Tern plugin (`window.luau`): supervises the helper, inserts into Tern panes, answers context requests, stores settings.
- `helper/` — a Rust program: low-level keyboard hook for hold-to-talk, an egui overlay that never takes focus (except while editing), window screenshots, clipboard paste, and a warm `omp --mode rpc` child for microphone capture, transcription and requests.

## Safety and privacy

- **Read-only agent.** omp may read anything and run inspection commands, but writing is blocked: the edit/write/memory-write tools are denied by policy; commands that write, delete, move, commit, install or run inline interpreter code are refused by pattern; every other command, eval cell and MCP call is checked by a judge model first. The judge fails open if it is unavailable; the patterns and denied tools always apply.
- **What is sent to the model:** your request, the focused window's title and screenshot, the selected text (copied with Ctrl+C outside terminals), and in Tern the focused pane's context. Plain dictation sends only the transcript.
- **Clipboard:** pasting temporarily replaces the clipboard and restores its *text* afterwards; images or files on the clipboard are not preserved. Transient contents are excluded from clipboard history.
- Speech-to-text runs wherever omp's dictation model runs (local by default). Hindsight memory is only queried when a request needs it, and nothing is retained.

## Limitations

- Windows only.
- Apps running as administrator receive neither the shortcut nor the paste.
- With several Tern windows open, only the first runs the helper.
- Quiet microphones transcribe poorly: omp's dictation applies no input gain, so raise the level at the source (headset software, Equalizer APO).
