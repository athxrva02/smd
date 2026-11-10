# CommonMark 0.31.2 fixtures

`spec-0.31.2.json` was downloaded unchanged from [the CommonMark 0.31.2 specification corpus](https://spec.commonmark.org/0.31.2/spec.json).

SHA-256: `d431b29d97b6f73e69d547109cf5081578fac931e72afe95639ebe766c1b2a20`.

The corpus has 652 normative examples and expected HTML, independently authored by the CommonMark specification project. Attribution: John MacFarlane and CommonMark contributors. The specification is licensed under [Creative Commons Attribution-ShareAlike 4.0](https://creativecommons.org/licenses/by-sa/4.0/); see [the specification license](https://spec.commonmark.org/0.31.2/).

The adapter test compares its CommonMark rendering with these expected results and separately verifies exact byte coverage. It narrowly normalizes `&quot;` versus literal double quotes in HTML text (never inside attributes), and records the exact extra newline difference in example 175 before a raw `<div>` inside a tight list item. These are renderer spelling differences; the Markdown source is never normalized. Passing this corpus establishes these examples under those explicit comparisons, not complete correctness of all possible documents or SMD mutations. GFM extensions are not enabled by this adapter.
