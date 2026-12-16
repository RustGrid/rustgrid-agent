## Frontend policy

Never propose, introduce, or extend React. Use Vue 3, TypeScript, and
`<script setup lang="ts">` for new frontend components. Always use
`$vue-best-practices` for Vue implementation, review, debugging, and refactoring.
Preserve existing behavior when migrating. Keep non-UI code framework independent.

After staging changes, run `python3 .github/frontend.py` from the repository root.
