# デプロイ手順（systemd）

ソースからビルドして systemd で運用する場合の標準手順をまとめる。テンプレートは `deploy/systemd/` にある。Docker Compose で運用する場合は README の手順が優先であり、本書は対象外とする。

実環境固有の値（ホスト名、トークン等）は本書に記載しない。設定値そのものではなく、ファイル配置と手順のみを扱う。

## 構成

| 対象 | 配置先（テンプレートの既定） |
|---|---|
| 実行ファイル | `/opt/discord-attendance-bot/bin/`（`discord-attendance-bot`、`attendance-view`、`attendance-maintenance`、`backup.sh`） |
| データ（DB・WAL・バックアップ） | `/var/lib/discord-attendance-bot/` |
| 環境ファイル | `/etc/discord-attendance-bot/core.env`、`view.env`（mode 0600、所有者 root） |
| unit | `/etc/systemd/system/discord-attendance-{core,view,backup}.service`、同 `.timer` |

ユーザーと権限の分離は次のとおりとする。

- 記録側はユーザー `attendance` で実行し、データディレクトリの所有者とする。unit の `UMask=0027` により、DB・`-wal`・`-shm`・ロックファイルは `0640` で作成される。
- 表示側は別ユーザー `attendance-view` で実行し、グループ `attendance` による読み取りだけを許可する。データディレクトリは `2750`（setgid、グループは読み取りと実行のみ）とし、表示側 unit には `ReadWritePaths` を付けない。`ProtectSystem=strict` により表示側の mount namespace ではデータディレクトリ自体が読み取り専用になる。したがって表示側の OS 権限では、DB 本体・`-wal`／`-shm`・親ディレクトリへの書き込み・新規作成・削除・置換がすべて拒否される。SQLx の readonly だけに依存しない。
- WAL の読み取りに書き込み権限は不要である。記録側が `WalAnchor` 接続で `-wal`／`-shm` を維持し、表示側は既存の wal-index を読み取り専用で使う。記録側の新規 commit は表示側から見える。`immutable` は live 更新検知を無効化するため使わない。
- バックアップ保存先（既定はデータディレクトリ配下の `backups/`）は `0700` とし、表示側からは読めないようにする。
- 環境ファイルは各プロセスの OS ユーザーからも読めないよう root 所有・0600 とし、systemd が root 権限で読み取ってプロセスへ渡す。

## 初期配置

1. ユーザーとディレクトリを作成する。

   ```sh
   useradd --system --home /var/lib/discord-attendance-bot attendance
   useradd --system --home /nonexistent attendance-view
   usermod -aG attendance attendance-view
   install -d -o attendance -g attendance -m 2750 /var/lib/discord-attendance-bot
   install -d -o attendance -g attendance -m 0700 /var/lib/discord-attendance-bot/backups
   install -d -o root -g root -m 0755 /opt/discord-attendance-bot/bin
   install -d -o root -g root -m 0700 /etc/discord-attendance-bot
   ```

2. ビルドして配置する。

   ```sh
   cargo build --release --locked
   install -m 0755 target/release/discord-attendance-bot /opt/discord-attendance-bot/bin/
   install -m 0755 target/release/attendance-view /opt/discord-attendance-bot/bin/
   install -m 0755 target/release/attendance-maintenance /opt/discord-attendance-bot/bin/
   install -m 0755 deploy/backup.sh /opt/discord-attendance-bot/bin/
   ```

3. 環境ファイルを作成する。変数名は `.env.example` を参照し、値は実環境のものを運用者が記入する。記録側と表示側で Discord Application が異なるため、ファイルは分ける。

4. unit を配置して有効化する。

   ```sh
   install -m 0644 deploy/systemd/*.service deploy/systemd/*.timer /etc/systemd/system/
   systemctl daemon-reload
   ```

## 初回起動

記録側がスキーマ migration を所有する。順序は厳守する。

1. 記録側を起動し、journal で migration の完了を確認する。

   ```sh
   systemctl start discord-attendance-core
   journalctl -u discord-attendance-core -f
   ```

2. 表示側を起動する。

   ```sh
   systemctl start discord-attendance-view
   systemctl enable discord-attendance-core discord-attendance-view
   systemctl enable --now discord-attendance-backup.timer
   ```

表示側は未移行の DB を開くことを拒否する。移行と競合した場合は systemd が再起動し、移行完了後に正常起動する。

## 更新

更新は、表示側のみの更新と、記録側／schema の更新に分ける。表示側だけの変更で記録側を再起動してはならない。migration の追加、`attendance-query` の SQL・接続管理の変更、表示側が前提とする台帳・schema の変更を含む場合は記録側／schema の更新として扱う。判断できない場合も記録側／schema の更新として扱う。

実行ファイルの差し替えは、一時名へ配置してから rename する。rename は稼働中プロセスの実行イメージを保持したまま差し替えを原子的に行うため、再起動するサービス以外へ影響しない。

### 表示側のみの更新

記録側は停止も再起動もしない。記録は更新中も継続する。

1. 表示側をビルドし、差し替える。

   ```sh
   cargo build --release --locked -p attendance-view
   install -m 0755 target/release/attendance-view /opt/discord-attendance-bot/bin/attendance-view.new
   mv /opt/discord-attendance-bot/bin/attendance-view.new /opt/discord-attendance-bot/bin/attendance-view
   ```

2. 記録側の PID を記録してから、表示側だけを再起動する。

   ```sh
   systemctl show -p MainPID discord-attendance-core
   systemctl restart discord-attendance-view
   systemctl show -p MainPID discord-attendance-core
   journalctl -u discord-attendance-view -n 100 --no-pager
   ```

3. 記録側の PID が変わっていないこと、表示側が正常起動したこと、パネルまたは記録コマンドで記録が継続できることを確認する。PID が変わっていた場合は、表示側のみの更新として扱えていないため原因を確認する。

### 記録側／schema の更新

1. 更新前にバックアップを取得する（バックアップの項を参照）。この時点の DB schema に対応する `attendance-maintenance` で取得し、検証成功を確認する。
2. 新しいソースを取得し、記録側・表示側・`attendance-maintenance` をビルドする。
3. 表示側を停止し、実行ファイルを差し替える。表示側は schema 更新中は起動しない。

   ```sh
   systemctl stop discord-attendance-view
   install -m 0755 target/release/discord-attendance-bot /opt/discord-attendance-bot/bin/discord-attendance-bot.new
   mv /opt/discord-attendance-bot/bin/discord-attendance-bot.new /opt/discord-attendance-bot/bin/discord-attendance-bot
   install -m 0755 target/release/attendance-maintenance /opt/discord-attendance-bot/bin/attendance-maintenance.new
   mv /opt/discord-attendance-bot/bin/attendance-maintenance.new /opt/discord-attendance-bot/bin/attendance-maintenance
   install -m 0755 target/release/attendance-view /opt/discord-attendance-bot/bin/attendance-view.new
   mv /opt/discord-attendance-bot/bin/attendance-view.new /opt/discord-attendance-bot/bin/attendance-view
   ```

4. 記録側を再起動し、migration の完了を journal で確認する。

   ```sh
   systemctl restart discord-attendance-core
   journalctl -u discord-attendance-core -n 100 --no-pager
   ```

5. 表示側を起動し、記録と表示の両方を確認する。

   ```sh
   systemctl start discord-attendance-view
   ```

migration が失敗した場合は表示側を起動せず、記録側を停止して、更新前バックアップと対応バイナリでリストア／ロールバックの手順に従う。適用済み migration は変更されないため、成功した更新で既存データは保持される。DB 構造の変更は新規 migration として配布される。

## バックアップ

- `discord-attendance-backup.timer` が毎日 03:30（ランダム遅延つき）に `backup.sh` を実行する。手動実行は `systemctl start discord-attendance-backup` とする。
- `backup.sh` は `attendance-maintenance backup` へ委譲する。稼働中 DB の一貫したスナップショットを `VACUUM INTO` で取得し、schema・migration 台帳・外部キー・整合性を検証してから確定する。既存の宛先は上書きしない。ファイル名は日時と PID を含むため、同じ秒の2回実行でも世代は置換されない。失敗した場合は既存世代を保持したまま非0で終了する。稼働中の `.db` ファイルを `cp` で複写してはならない（WAL の内容が欠ける）。
- 検証はバイナリ自身の migration と台帳・schema を照合するため、バックアップ・検証・復元には DB の schema と同一リリースの `attendance-maintenance` を使う。旧 schema の DB は対応する旧リリースのバイナリで扱い、復元後に記録側の起動で migration する。schema の無い DB や台帳の壊れた DB は検証で失敗し、バックアップは作成されない。
- 既定の保存先は `/var/lib/discord-attendance-bot/backups/`（`0700`、表示側からは読めない）、保持期間は30日である。環境変数で変更できる（`deploy/backup.sh` の冒頭を参照）。

## リストア

復元は `attendance-maintenance restore` の検証付き手順で行う。宛先が既に存在する場合は拒否されるため、稼働中の DB を直接上書きすることはできない。

1. 表示側・記録側の順で両方を停止する。DB ファイルを差し替える間、どちらのプロセスも DB を開いていてはならない。

   ```sh
   systemctl stop discord-attendance-view discord-attendance-core
   ```

2. 現在の DB 一式（`.db`、`.db-wal`、`.db-shm`、ロックファイル）を退避する。退避先に同名ファイルがある場合は上書きせず、別の名前を使う。
3. バックアップを検証付きで復元する。宛先は存在しないパスを指定する。バックアップの schema に対応するリリースの `attendance-maintenance` を使う（バックアップの項を参照）。

   ```sh
   sudo -u attendance /opt/discord-attendance-bot/bin/attendance-maintenance restore \
     /var/lib/discord-attendance-bot/backups/attendance-YYYYMMDD-HHMMSS-PID.db \
     /var/lib/discord-attendance-bot/attendance.db
   ```

   復元前にバックアップ自体が検証され、復元後のコピーも検証される。検証に失敗した場合は宛先は作成されず、退避した現在の DB 一式も変更されない。
4. 復元した DB の所有者とパーミッションを設定する。バックアップは `0600` で作成され、復元でもその権限が引き継がれるため、この調整をしないと表示側（グループ読み取り）が DB を開けない。バックアップ本体の権限は変更しない。

   ```sh
   chown attendance:attendance /var/lib/discord-attendance-bot/attendance.db
   chmod 0640 /var/lib/discord-attendance-bot/attendance.db
   ```

   あわせて、対応する `-wal`／`-shm` が残っていないことを確認する。残っている場合は退避済みであることを確認してから取り除く。
5. 記録側を起動して移行と起動を確認し、次に表示側を起動する。

リストアした DB が現行バイナリより古いスキーマの場合、起動時 migration が自動で適用される。新しいスキーマの DB を古いバイナリで開くことはできない（ロールバックの項を参照）。

## ロールバック

1. 表示側・記録側の順で停止する。
2. 実行ファイルを以前のリリースのものへ戻す。
3. ロールバック先バイナリが対応するスキーマより新しい DB しかない場合は、先にそのスキーマ時点のバックアップへリストアする。migration は後方互換の自動ダウングレードを行わないため、この確認を省略してはならない。
4. 記録側・表示側の順で起動する。

## ログ確認

```sh
journalctl -u discord-attendance-core -n 200 --no-pager      # 記録側
journalctl -u discord-attendance-view -n 200 --no-pager      # 表示側
journalctl -u discord-attendance-backup --no-pager           # バックアップ
systemctl status discord-attendance-core discord-attendance-view
systemctl list-timers discord-attendance-backup.timer
```

状態の一括確認には `scripts/health-check.sh` が使える（docs/monitoring.md を参照）。
