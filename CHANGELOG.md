# Changelog

## Unreleased

- Live Chat's widget script now loads from `https://api.hibira.io/live-chat/w/v1.js`, Live Chat's new address. The old `https://chat.hibira.io/w/v1.js` keeps working; sites with a Content Security Policy should allow `https://api.hibira.io`.

## 0.2.0

- Waiting rooms: `Guard::fail_open` (off by default) lets visitors without a pass through when the Hibira waiting page can't be reached (timeout, network error or 5xx, checked with a 1.5 s timeout and cached 15 s). The Axum and Actix Web middleware add a `FailOpen` extension to those requests; `Guard::reachable()` and `Guard::decide_with_fail_open()` for other frameworks.

## 0.1.0

- First release: realtime trigger, channel auth, user sign-in and webhooks; waiting room passes with Axum and Actix Web middleware; Chat API; Approvals with callback verification; Live Chat verified visitors.
