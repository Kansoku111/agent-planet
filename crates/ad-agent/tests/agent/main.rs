//! 台本どおりに応答する偽の Provider と偽の Tool でループを確かめる。
//! 時間は tokio の仮想時間 (`start_paused`) なので、待ち時間は実際にはかからない。

mod basics;
mod compaction;
mod control;
mod goal;
mod recovery;
mod support;
mod timing;
