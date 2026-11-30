# ptc

PTC の実行エンジン（`engine/`）。設計と組み込みの段取りは [docs/ptc.md](../docs/ptc.md)、エンジンとのやり取りは [engine/PROTOCOL.md](engine/PROTOCOL.md)。

元は E:\ptc-zero（2ef7ce6）の `engine/`。以後の変更はこちらで行う。`proctree.js` は、エンジンが自分でコマンドを動かすとき（`PTC_ENGINE_SHELL_HOST` なし）だけ使う。

テスト: `npm run test:ptc`
