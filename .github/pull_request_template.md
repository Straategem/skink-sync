## What does this change?

<!-- A sentence or two. Link the issue if there is one: "Fixes #123". -->

## How did you test it?

- [ ] `npm test` passes
- [ ] Tried it in the app (`npm run dev`) or the browser demo (serve `ui/`)
- [ ] Tested on: Windows / macOS / Linux <!-- delete as appropriate -->

## Checklist

- [ ] Engine behaviour changes come with a unit test
- [ ] No risk to user data (versioning over deletion, temp file + rename, verify after copy)
- [ ] New Tauri commands have a demo stub in `ui/app.js`
- [ ] User or file-system text inserted into HTML goes through `esc()`
