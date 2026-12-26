Changed

- `tga collect` stores each repository's pull requests as soon as that repository's listing ends, in one transaction, instead of after every repository of every provider is listed. A collect killed mid-listing keeps every repository listed before the kill (#337).
- The GitHub PR listing is ordered by last update and stops after the first page holding a pull request updated before the repository's watermark, stored in the new `pr_list_watermarks` table (migration 48). A repository with no watermark, and every repository under the new `tga collect --full-pr-list` flag, is listed in full. A listing stopped by an error, a rate limit or the page cap keeps the old watermark (#337).
