Fixed
- `tga jira sync` now quotes the project key in its JQL (`project = "IS"`), so a project whose key is a JQL reserved word such as `IS` no longer fails every sync with HTTP 400 from `/rest/api/3/search/jql`. A `"` or `\` in a key reaching the query builder is escaped, so it cannot close the string (#301).
