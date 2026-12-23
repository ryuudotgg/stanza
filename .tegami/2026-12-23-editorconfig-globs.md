---
packages:
  "@ryuugg/stanza": patch
---

### 🎨 Stanza reads complex EditorConfig patterns faster

Stanza spends less time loading `.editorconfig` files when several brace groups in one section repeat a long file name across many patterns.
