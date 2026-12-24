# Third-party notices

The Git repository components, component behavior tests, and clipboard runtime
are adapted from [Phoenix Duskmoon UI](https://github.com/duskmoon-dev/phoenix-duskmoon-ui),
version 9.16.7. The Git component source was verified against commit
`f5336d1e8df0f567fa126ecbb985d2ef33f57a1b`. Original source paths:

- `apps/phoenix_duskmoon/lib/phoenix_duskmoon/component/data_display/git_repository.ex`
- `apps/phoenix_duskmoon/test/phoenix_duskmoon/component/data_display/git_repository_test.exs`
- `apps/phoenix_duskmoon/assets/js/phoenix_duskmoon.js`
- `apps/phoenix_duskmoon/test/js/phoenix_duskmoon.test.js`

Local changes rename exports/selectors, add independent repository-name links,
and adapt clipboard tests to Node's built-in test runner.

## Duskmoon Icons

The original [Duskmoon UI icons](https://github.com/duskmoon-dev/design/tree/main/icons/ui)
by Duskmoon design / OpenAI and the [`duskmoon_icons` implementation](https://github.com/duskmoon-dev/duskmoon-web/tree/main/phoenix/apps/duskmoon_icons)
© 2022 Jonathan Gao are licensed under
[CC BY-NC-ND 4.0](https://creativecommons.org/licenses/by-nc-nd/4.0/).
Fornacast renders the original artwork from the package.

## MIT license for the adapted Phoenix Duskmoon UI components

Copyright (c) 2022 Jonathan Gao

Permission is hereby granted, free of charge, to any person obtaining
a copy of this software and associated documentation files (the
"Software"), to deal in the Software without restriction, including
without limitation the rights to use, copy, modify, merge, publish,
distribute, sublicense, and/or sell copies of the Software, and to
permit persons to whom the Software is furnished to do so, subject to
the following conditions:

The above copyright notice and this permission notice shall be
included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE
LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION
OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION
WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
