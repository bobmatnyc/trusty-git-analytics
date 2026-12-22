Fixed

- `tga collect` / `tga analyze` now retry a fetch that fails with `unexpected EOF` or `early EOF` (for example `unexpected EOF; class=Http (34)` on a large pack), under the existing #262 retry policy, instead of failing the run after one attempt (#341).
