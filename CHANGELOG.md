# Changelog

## Unreleased

- 依存関係のセキュリティ更新を行った。`serde_json` を 1.0.151 から 1.0.157 へ更新し、RUSTSEC-2026-0649・RUSTSEC-2026-0650・RUSTSEC-2026-0659 を解消した。`serde`・`serde_core`・`serde_derive` を yank 済みの 1.0.229 から 1.0.230 へ更新した。変更は `Cargo.lock` のみであり、コードの変更はない（#42）。`chrono` の unmaintained 警告（RUSTSEC-2026-0543）は残存しており、扱いは別途判断する。
- 既存DBのまま更新できるよう migration を分離した。`0001` を当初の内容へ固定し、学年・学科コース・清掃透かしの列を `0002` へ移した。開発中の統合版 `0001` を適用済みのDBは、記録側の起動時にデータを保持したまま自動で修復する（#48）。今後は適用済み migration を変更しない。
- 自動修復の再構築先を version 2 までの migration から構築するよう修正した。全 migration から構築すると、将来追加する migration の列が再構築時点で存在してしまい、その migration の適用が重複エラーになる（#51）。
- 起動時 migration を単一接続の即時トランザクションで直列化した。記録側の同時起動でも migration が競合しなくなった（#53）。
- テーブルだけが存在し migration 台帳の無いDBを、理由を明示して拒否するようになった（#54）。
- 表示側の台帳検査を前方互換にした。version 1 から連番で全て成功していれば、将来の migration を含む台帳でも表示側が起動できる（#55）。
- migration 失敗時のエラーメッセージの重複表示を解消した（#56）。
- 自動修復を既知の統合版 `0001`（3種）に限定した。未知のチェックサムや、既知 variant から逸脱したスキーマは、DBを変更せず原因と復旧手順を表示して停止する。修復の前後でレコード数・整合性・外部キーを検証し、失敗した場合は修復全体をロールバックする。起動時 migration で変更した接続単位の `PRAGMA`（`foreign_keys`・`busy_timeout`）を元の値へ復元するようになった（#59）。

- パネル設置チャンネルで、記録用 Bot が出した前日以前のメッセージを日次処理と起動時に削除する機能を追加。パネル自体が対象の場合は当日分へ置き換える。
- パネル設置チャンネルへ新しいメッセージが投稿された場合に、パネルを再投稿して常に最下部へ維持する機能を追加。
- 月次exportにExcel（xlsx）出力を追加。`format:excel` でExcelのみ、既定の `all` でもCSV・PDFとあわせて出力する。日別と合計の時間は合計計算ができる数値として書き込む。
- プロフィールに学科・コース（文字列）を追加し、CSV一括登録の任意列と帳票表示に対応した。
- PDF・Excelの上部に活動状況ヘッダ（令和◯年度活動状況・プロジェクト名・記入者・TA氏名・確認印）を表示するようにした。exportの引数で指定でき、未指定時は環境設定を使う。
- PDF・Excelの様式を変更した。日別セルは活動した日に◯、合計列は活動日数とし、氏名情報は学年・学科・コース・氏名のみとした。日付見出しは月/日形式とした。
- 帳票に合計時間バージョン（日別に活動時間、合計列に合計時間、ファイル名に `-time`）を追加した。ExcelはA4横・横幅1ページに収まる印刷設定とした。
- PDFの表をExcelシートと同じ体裁（学年・学科コース・氏名の分離列、見出し行の網掛け、ヘッダの縦並び）にそろえた。
- 表示名の「本名」を「氏名」へ変更した（内部の項目名とCSV見出しの別名は従来どおり）。
- PDF・Excelの学年列を「X年」表示にそろえ、帳票仕様をSPECIFICATION・README・受入手順と整合させた。
- 記録用 Bot に `/attendance panel` と共用 join・exit ボタンを追加。操作結果の永続化による重複排除と本人限定の応答を実装。
- 試作中の schema を初期 migration 1本へ統合。旧テストDBとの後方互換は保証しない。（この統合は #48 で解消した。下記参照）

- 設定見本をルートの `.env.example` に統一。Composeは単一の `.env` からサービスごとに必要な変数だけを渡す。

- 月次exportに `format:csv` を追加。CSVを先に送信し、PDF失敗時も取得可能にした。添付を1ファイルずつ送り、個別上限とリクエスト容量を検査する。
- `main`・`dev`・`feat/*` / `fix/*` のブランチ運用と、テスト環境での受入手順を文書化。
- 記録プロセスと readonly 表示プロセスを分離。表示には別 Discord Application が必要。
- status/list/history/month/export を `/attendanceview` へ移動。記録・プロフィール更新コマンドは維持。
- 表示のみの更新・停止、readonly DB 接続、Docker 読み取り専用マウント、スキーマ互換性検査を追加。
- 移行手順は [docs/process-separation.md](docs/process-separation.md) を参照。

このプロジェクトの主な変更を記録します。形式は[Keep a Changelog](https://keepachangelog.com/ja/1.1.0/)を参考にし、versionはSemantic Versioningに従います。

## [Unreleased]

## [1.0.0] - 2026-08-22

### Added
- プロフィールに学年（school_year）を追加し、PDF・CSVへ「X年」として表示するようにした。管理者が名前・Discord ID・学年のCSVを添付して一括登録する `/attendanceexport importprofiles` を追加。

- 引数なしで動く1 Guild向けstandalone設定
- タイムゾーン、自動終了、ステータス表示、更新間隔、SQLite同期方式の設定
- 人数だけを表示して名前を公開しないステータスモード
- 本人によるプロフィール解除と全個人データの完全消去
- 公開月次exportの`confirm_public:true`確認と監査ログ
- オンラインバックアップ、整合性検査、安全な復元を行う`attendance-maintenance`
- Dockerfile、Compose、バックアップ／復元／個人情報の運用文書
- Dependabot、MSRV検査、コンテナbuildを含むCI

### Changed

- SQLx 0.9へ更新し、WAL-reset破損バグ修正版のSQLite 3.51.3を固定
- SQLiteの既定を`WAL + synchronous=FULL`へ変更
- 対象を日本語圏のクラブ・チーム向け1 GuildセルフホストBotとして明文化

### Security

- 既知のWAL-reset破損バグを含むSQLite runtimeでは起動・保守操作を拒否
- 個人情報を含む公開帳票に明示確認を追加

## [0.0.0]

- 初期試作版。現在のv1 schemaとの移行互換性はありません。
