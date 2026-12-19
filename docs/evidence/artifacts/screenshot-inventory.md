# Screenshot and handbook verification inventory

Date: 2026-12-19

Method: inspected Markdown image references and handbook `fig()` calls, checked target existence, and ran the handbook build's integrity checks. No GoshCoder terminal session was launched and no screenshots were captured for 2.4.1.

## Build result

`python docs/handbook/src/build.py` completed successfully and reported:

```text
missing anchors: [] missing shots: [] duplicate ids: []
```

The generated `docs/handbook/index.html` describes GoshCoder 2.4.1 and includes the `v241-state-persistence` maintenance unit. The historical 0.6.0 audit metadata remains unchanged.

## Markdown references

The rewritten README uses `docs/screenshots/tui-240-sidebar.png`. The user guide uses `docs/screenshots/wizard-stage1-welcome.png` and `docs/screenshots/tui-240-sidebar.png`. Both targets exist and have non-empty alternative text.

Earlier documents referenced additional wizard, provider-usage, arbitrator, and coding-agent images. The rewritten guide preserves representative wizard and provider-usage images while linking to the handbook for the full visual tour. No referenced image file was deleted.

## Handbook assets

All 57 statically discovered handbook screenshot references resolve to files under `docs/handbook/screenshots/`. Nine files that also exist under `docs/screenshots/` are byte-identical copies: `tui-240-sidebar.png`, `wizard-model-picker.png`, `wizard-stage1-welcome.png`, `wizard-stage2-providers.png`, `wizard-stage3-team.png`, `wizard-stage4-mission-scope.png`, `wizard-stage6-git.png`, `wizard-stage7-failover.png`, and `wizard-stage9-validation.png`.

## Currency and limitations

The current feature screenshots were captured for 2.4.0. They have not been recaptured or compared pixel-by-pixel with a running 2.4.1 session. Historical screenshots remain labeled by their original release where the handbook provides that context.

The build checks establish file existence, anchor integrity, and unique IDs. They do not establish that a screenshot matches the current interface, that its content is readable at every viewport size, or that the handbook is accessible. Updating only one copy of a duplicated screenshot would desynchronize the README/guide from the handbook, so future captures should update both paths or document a single-source build step.