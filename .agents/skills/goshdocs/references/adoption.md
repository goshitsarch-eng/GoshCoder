# Adopt GoshDocs incrementally

Inspect the repository before selecting a profile. Look for existing README files, documentation directories, website content, API references, release records, screenshots and evidence. Preserve useful material and map it in `.goshdocs.yaml` instead of moving files only to match a conventional layout.

Run `goshdocs scan` to inventory Markdown and classify likely document types. Run `goshdocs check` with the selected profile to establish a baseline. Review required documents separately from recommended ones. A small CLI should not inherit the documentation burden of an operating system.

For a project with substantial documentation debt, create an explicit baseline with `goshdocs check --write-baseline .goshdocs-baseline.json`, review it and commit it with the configuration. Later runs can use `goshdocs check --baseline .goshdocs-baseline.json` so that new findings block while existing findings remain visible. Do not treat the baseline as proof that old problems were fixed.

Correct missing required documents and deterministic errors first. Then review advisory findings in context. A long command reference can legitimately contain long lists, and a detailed technical manual can legitimately be long. Remove marketing claims, placeholders, broken links and unsupported claims before making cosmetic changes.

Update the baseline only after reviewing the remaining findings. Keep the reason for each exception and give temporary exceptions an expiry date.