# DB 切り替えの再開前にエンティティを照合する

新規受付を止め、キューの排出が完了したら、移行元を `full_lock` にしたまま実行します。

```sh
yorishiro task cutover_entities mode:snapshot manifest:/secure/path/entities.json
```

照合ファイルにはエンティティの ID と SHA-256 を記録します。
エンティティの本文は含まず、既存のファイルは上書きしません。
運用者だけがアクセスできるディレクトリに保存してください。

転送後、移行先を `full_lock` にしたまま、移行先の設定で実行します。

```sh
yorishiro task cutover_entities mode:verify manifest:/secure/path/entities.json
```

`missing`（不足）、`extra`（余剰）、`mismatched`（不一致）がすべて空であることを確認します。
オブジェクトのキー順と数値の等価な表記は結果に影響しません。
配列の順序は比較します。
時刻は PostgreSQL に合わせてマイクロ秒精度で比較します。

失敗したら移行先のロックを維持し、移行元を残して、出力された ID を調べます。
このコマンドで照合するのはエンティティの属性です。
他のテーブルやキューの移行結果は別途確認が必要です。
