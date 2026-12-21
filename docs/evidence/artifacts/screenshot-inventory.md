# Screenshot and handbook verification inventory

Date: 2026-12-21

Method: `goshcoder.exe` 3.0.0 (release candidate, cross-compiled) was run on
Windows 11 under ConPTY through pywinpty with an isolated
`GOSHCODER_AGENT_DIR`; the terminal was emulated with pyte at 150x42 and
rendered to PNG with Pillow (Consolas 18 px, 22 px line height). Each image
is the screen after the stated keys. Markdown image references and handbook
`fig()` calls were then checked against the files, and the handbook build's
integrity checks were run.

## Recaptured from 3.0.0

| File | Shows | Keys |
| --- | --- | --- |
| `wizard-step1-coder.png` | Step 1 of 9, the Coder, with host discovery running | `goshcoder setup`, 12 s |
| `wizard-model-picker.png` | The model picker over installed agents and configured providers with billing per model | Enter on the Model row |
| `wizard-step4-authorization.png` | Step 4, mission authorization | Tab x3 |
| `wizard-step7-review-audits.png` | Step 7, review and audits with the managed verification command | Tab x6 |
| `wizard-step9-review.png` | Step 9, review and save | `goshcoder setup --edit` |

The same five files are in `docs/screenshots/` and `docs/handbook/screenshots/`
(byte-identical). The ten-stage 2.4.0 wizard images (`wizard-stage*.png`)
were removed from both directories; nothing references them.

## Not recaptured

`tui-240-sidebar.png` (README and user guide) still shows the 2.4.0 sidebar.
The 3.0 mission sidebar was not captured: the live mission was stopped by
the acceptance host before the fullscreen session was opened on it. The
other handbook images are labeled by release in their captions where the
handbook provides that context.

## Build result

`python3 docs/handbook/src/build.py` reported
`missing anchors: [] missing shots: [] duplicate ids: []`
(see `handbook-build.txt`).

## Limitations

Cell-grid rendering is not a terminal emulator capture; fonts, colors and
spacing differ. No pixel comparison with a running session was made and
accessibility was not assessed.
