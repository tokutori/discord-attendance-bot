# 監視・ヘルスチェック

重い外部サービスを導入せず、systemd の journal と読み取り専用クエリだけで運用状態を確認する手順をまとめる。

## 一括確認：health-check.sh

```sh
scripts/health-check.sh
```

確認する項目は次のとおりである。異常（NG）があれば終了コード 1 を返すため、cron や timer から呼んで通知に接続することもできる。秘密情報は出力しない（unit の状態、ファイル名、サイズ、件数、時刻のみ）。

| 項目 | 判定 |
|---|---|
| Core／View の unit が active か | でなければ NG |
| バックアップ timer が active か | でなければ WARN |
| DB ファイルの存在、DB／WAL／SHM のサイズ | DB が無ければ NG |
| データディレクトリのディスク空き容量 | 10% 以下で NG、20% 以下で WARN |
| 最終バックアップの経過時間 | 48時間を超えると WARN |
| 自動終了の最終適用時刻、最終のセッション更新時刻、活動中セッション数 | 参考表示。照会失敗（破損・schema 不在等）は NG、sqlite3 未導入時は WARN で省略 |

閾値とパスは環境変数で変更できる（`scripts/health-check.sh` の冒頭を参照）。

このスクリプトは systemd で運用していない環境（Docker 等）でも、unit 確認が WARN になるだけで残りの確認は動作する。

## journal で確認する項目

次の指標は DB に保持されず、プロセスのログにのみ現れる。定期確認では journal を対象期間で検索する。

### 記録の失敗

```sh
journalctl -u discord-attendance-core --since today --no-pager | grep -iE 'error|failed'
```

パネル操作は失敗時に理由つきでログへ残る。`failed to move the panel`、`panel management` 等の文言も対象に含めること。

### パネル清掃の最終成功

清掃は起動時と日次（現地時刻の深夜）に行われ、処理があった場合に `cleaned previous-day bot messages` が件数つきで記録される。`blocked` が増え続けている場合は、ピン留めされた Bot メッセージが残っていないか確認する。

```sh
journalctl -u discord-attendance-core --no-pager | grep 'cleaned previous-day bot messages' | tail
```

### 自動終了の最終成功

DB から直接確認できる（読み取り専用）。

```sh
sqlite3 'file:/var/lib/discord-attendance-bot/attendance.db?mode=ro' \
  "SELECT datetime(MAX(applied_at), 'unixepoch') FROM attendance_auto_end_events;"
```

### 帳票の失敗

表示側のログで export の生成・送信失敗を確認する。ファイル単位の成否は実行者への応答にも表示される。

```sh
journalctl -u discord-attendance-view --since today --no-pager | grep -iE 'export|error|failed'
```

### バックアップの最終成功

```sh
journalctl -u discord-attendance-backup --no-pager | tail
ls -lt /var/lib/discord-attendance-bot/backups/ | head
```

## 異常時の初動

1. `systemctl status` で再起動回数制限（StartLimit）に達していないか確認する。達している場合は `systemctl reset-failed` の前に journal で根本原因を確認する。
2. ディスク空き容量不足は WAL の肥大化と合わせて確認する。DB 本体より WAL が大きい状態が続く場合は、記録側の再起動で checkpoint が進むかを確認する。
3. バックアップが古い場合は timer の有効化と、`attendance-maintenance` バイナリの配置・DB schema との対応（docs/deployment.md のバックアップの項）を確認する。
