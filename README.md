# media-proxy-rs

## misskey/cherrypick用メディアプロキシのrust実装

機能的には互換性を維持しつつ、様々な画像形式のデコードに対応  
ほとんどの画像読み書きに[image crate v0.25](https://crates.io/crates/image/0.25.5)を使用しています

## 設定ファイル

環境変数`MEDIA_PROXY_CONFIG_PATH`を設定する事でファイルの場所を指定できます  
デフォルト値は`$(pwd)/config.json`です  
十分に強力なマシンでは`encode_avif`を`true`に変更することでAVIFエンコードを利用する事ができます

### max_size の既定値変更

`max_size` の既定値が 256MB (268435456) から **32MB (33554432)** に変更されました。  
既存の `config.json` を使用している環境では設定値がそのまま使われるため影響はありません。  
運用中の環境でも、実際に必要な上限に合わせて `max_size` の見直しを推奨します。

## リバースプロキシでキャッシュする
`examples/nginx.conf`はレスポンスをキャッシュするnginx設定の例です  
キャッシュキーでは`url`パラメータと6つのフラグ(`avatar`, `preview`, `badge`, `emoji`, `static`, `fallback`)のみを参照します。プロキシが読み取るのはこれだけだからです  
リクエストパスやクエリパラメータの並び順、上記以外のパラメータはレスポンスを変えないため、同じキャッシュエントリを共有します  
`url`が無い、または`url`が複数あるリクエストは400で拒否します。nginxは最初の`url=`の値しか読まないためです  
パラメータ名がパーセントエンコードされたリクエストも400で拒否します。nginxはキーを作る際に名前をデコードできないためです  
`encode_avif`が`true`の場合、レスポンスは`Accept`ヘッダーにも依存するため、設定例ではキーに含めています。`false`ならこの部分は省略できます  
Rangeリクエストはプロキシへ転送され、キャッシュからの応答も保存も行いません。動画と音声ファイルは素通しされ、Rangeの無いレスポンスがキャッシュされます  
サイズはキャッシュ領域全体を`max_size=10g`で制限します。`examples/nginx.conf`では応答の`Content-Length`と`proxy_no_cache`でキャッシュ対象ファイルサイズ上限を実装しています。200KB以下の応答のみが保存され、それを超える場合と`Content-Length`が無いレスポンスは保存されずにクライアントへストリーミングされます。変換後のサイズと品質は`config.json`の`webp_quality`(透過の無い画像はJPEGで出力するため`jpeg_quality`も)で制御できます

## target support

- [x] x86_64-unknown-linux-musl
- [x] aarch64-unknown-linux-musl
- [x] armv7-unknown-linux-musleabihf
- [x] arm-unknown-linux-musleabihf
- [x] i686-unknown-linux-musl
- [x] riscv64gc-unknown-linux-musl

## ビルド(x64 Docker)

Dockerを使用する場合はbuildxとqemuによるクロスコンパイルが利用できます  
ビルド対象プラットフォームはtarget supportの項目を参照してください

1. `git clone https://github.com/jj1guj/media-proxy-rs && cd media-proxy-rs`
2. `docker build -t media-proxy-rs .`

## ビルド(Docker aarch64等その他)

./crosstiles/arm64.shのMUSL_NAMEと./crossfiles/deps.shのmuslをダウンロードする処理を調整する必要があります

## プラットフォーム最適化

amd64ではデフォルトでx86-64-v3向けにビルドしますが、x86-64-v3未満の環境やx86-64-v4向け最適化利用したい場合./crosstiles/amd64.shのRUSTFLAGSを編集してください
他プラットフォームであればarm64.shやriscv64.shの編集でRUSTFLAGSを変更してください
最も簡単なのはtarget-cpu=nativeを指定し、実行環境と同じCPUでビルドする方法です

## ビルド(x64 Debian系)

この方法では`x86_64-unknown-linux-gnu`向けにビルドします  
すべてを静的に組み込むmusl系とは異なる共有ライブラリを必要とする場合があります

1. https://www.rust-lang.org/ja/tools/install に従ってrustをインストール
2. `apt-get install -y build-essential meson ninja-build pkg-config nasm git python3 libglib2.0-dev`
3. `git clone https://github.com/jj1guj/media-proxy-rs && cd media-proxy-rs`
4. `bash crossfiles/build-libvips.sh`
5. `cargo build --release`

## Node.js バインディング (napi)

画像のリサイズ、再エンコード機能のみ提供されます  
npmへの公開は当面行わず、CIでのビルドとテストのみ行います

対応プラットフォーム:

- `linux-x64-gnu` (glibc 2.28 以上)
- `linux-arm64-gnu` (glibc 2.28 以上)
- `linux-x64-musl` (Alpine など)
- `linux-arm64-musl` (Alpine など)

配布用のバイナリのため、`vips`・`heic` featureは含めません(VIPSネイティブ形式・HEICは読み込めません)

## 対応する画像形式

- AVIF(dav1d)
- BMP
- DDS
- Farbfeld
- GIF
- HDR
- ICO(png+rgba not support)
- JPEG
- EXR
- PNG
- PNM
- QOI
- TGA
- TIFF
- WebP
- JPEG XL(jxl-oxide)
- JPEG 2000(openjp2)
- JPEG XR(jxrlib)
- HEIC(`heic` feature。既定で有効)
- MNG (MNG-LC規格相当。埋め込まれたJNG(JPEG)メンバーもデコード)
- JNG (単体 `.jng` ファイル、およびMNG埋め込みの両方に対応)
- PDF
- VIPSネイティブ形式(`vips` feature。既定で有効)

## 設定項目一覧

| 項目                           | 型        | 既定値                          | 説明                                                                         |
| ------------------------------ | --------- | ------------------------------- | ---------------------------------------------------------------------------- |
| `bind_addr`                    | string    | `"0.0.0.0:12766"`               | バインドアドレス                                                             |
| `timeout`                      | u64       | `10000`                         | 外部リクエストのタイムアウト(ms)                                             |
| `user_agent`                   | string    |                                 | User-Agent ヘッダ                                                            |
| `max_size`                     | u64       | `33554432` (32MB)               | ダウンロードの最大バイト数。**既定値が256MBから32MBに変更されました**        |
| `proxy`                        | string?   | `null`                          | HTTPプロキシURL                                                              |
| `filter_type`                  | string    | `"Triangle"`                    | リサイズフィルタ                                                             |
| `max_pixels`                   | u32       | `2048`                          | 最大ピクセル寸法                                                             |
| `webp_quality`                 | f32       | `75.0`                          | WebPエンコード品質(0-100)                                                    |
| `encode_avif`                  | bool      | `false`                         | AVIFエンコードを有効にする                                                   |
| `jpeg_quality`                 | i32       | `85`                            | JPEG出力品質(0-100)。従来は`webp_quality`を流用していた                      |
| `webp_method`                  | i32       | `4`                             | WebPエンコードのmethod(0-6)。小さいほど高速だが圧縮率が下がる                |
| `slow_log_ms`                  | u64       | `50`                            | この時間(ms)未満かつ正常完了のリクエストはログをDEBUGに降格                  |
| `enable_cache`                 | bool      | `true`                          | レスポンスキャッシュの有効/無効                                              |
| `cache_max_bytes`              | u64       | `134217728` (128MB)             | キャッシュ合計バイト数上限                                                   |
| `cache_entry_max_bytes`        | u64       | `5242880` (5MB)                 | 1エントリの最大バイト数                                                      |
| `cache_ttl_secs`               | u64       | `3600`                          | キャッシュTTL(秒)                                                            |
| `negative_cache_404_ttl_secs`  | u64       | `3600`                          | 上流404のネガティブキャッシュTTL(秒)。`0`で無効                              |
| `negative_cache_410_ttl_secs`  | u64       | `86400`                         | 上流410のネガティブキャッシュTTL(秒)。`0`で無効                              |
| `negative_cache_max_entries`   | usize     | `16384`                         | 404/410ネガティブキャッシュの最大URL数                                       |
| `passthrough_max_bytes`        | u64       | `1048576` (1MB)                 | パススルー対象の最大バイトサイズ                                             |
| `dns_negative_ttl_secs`        | u64       | `10`                            | DNS解決失敗のネガティブキャッシュTTL(秒)                                     |
| `dns_timeout_ms`               | u64       | `4000`                          | DNS解決のタイムアウト(ms)。タイムアウト時は1回リトライ                       |
| `dns_ttl_secs`                 | u64       | `300`                           | DNSキャッシュのTTL(秒)                                                       |
| `dns_cache_max_entries`        | usize     | `1024`                          | DNSキャッシュの最大エントリ数                                                |
| `max_concurrent_downloads`     | usize     | `24`                            | ダウンロードの最大同時接続数                                                 |
| `inflight_buffer_budget_bytes` | u64       | `268435456` (256MB)             | 同時ダウンロードの合計バイト予算                                             |
| `connect_timeout_ms`           | u64       | `3000`                          | TCP接続タイムアウト(ms)。`timeout`より小さく設定すること                     |
| `fetch_retry_delay_ms`         | u64       | `500`                           | 接続失敗時のリトライ前待機(ms)                                               |
| `host_throttle`                | object?   | `null`                          | ホストごとに独立したToken Bucketと429クールダウン設定                        |
| `enable_source_cache`          | bool      | `false`                         | 変換前レスポンスの永続ディスクキャッシュを有効化                             |
| `source_cache_path`            | string    | `/var/cache/media-proxy/source` | source cacheの保存先ディレクトリ                                             |
| `source_cache_capacity_bytes`  | u64       | `26843545600` (25GiB)           | source cacheのディスク容量上限                                               |
| `source_cache_entry_max_bytes` | u64       | `33554432` (32MiB)              | source cacheへ保存する本文の最大サイズ                                       |
| `source_cache_ttl_secs`        | u64       | `43200`                         | source cacheをfreshとして使う期間(秒)                                        |
| `source_cache_stale_secs`      | u64       | `86400`                         | fresh期限後に障害救済へ使える期間(秒)                                        |
| `otlp_metrics_endpoint`        | string?   | `null`                          | OTLP/HTTP metrics送信先。`/v1/metrics`を含む完全なURL。`null`で無効          |
| `otlp_export_interval_ms`      | u64       | `5000`                          | OTLP metrics送信間隔(ms)                                                     |
| `otlp_service_name`            | string    | `"media-proxy-rs"`              | OpenTelemetryの`service.name`                                                |
| `allowed_networks`             | string[]? | `null`                          | 許可するCIDR。ヘルスチェック等でloopbackを使う場合は`["127.0.0.1/32"]`を追加 |
| `blocked_networks`             | string[]? | `null`                          | 遮断するCIDR                                                                 |
| `blocked_hosts`                | string[]? | `null`                          | 遮断するホスト名                                                             |

すべての追加項目は `#[serde(default)]` 付きのため、既存の config.json をそのまま使えます。

source cacheは要求元URLをキーに200レスポンスの本文を保存します。fresh hitもクライアントへ直接返さず、通常と同じ画像変換処理を通します。DNS・接続・本文読込みの失敗、429、5xxでは、変換後stale cacheを優先し、利用できない場合だけsource staleを再変換します。Rangeリクエストは対象外です。同じ`source_cache_path`を複数processまたは複数replicaから共有しないでください。

`connect_breaker`を設定すると、接続できなくなった上流ホストへの要求を一定時間すぐに失敗させます。同じホストへのリクエストが接続段階で失敗する（接続エラー、または応答前のタイムアウト）ことが`failure_threshold`回（既定3）続くと、`open_secs`秒（既定60）の間はそのホストへ接続せず、staleがあればstaleを、なければ`X-Proxy-Error: UpstreamUnavailable`と`Retry-After`付きで接続失敗時と同じ応答を返します。遮断中は接続失敗後の再試行も行いません。期間が過ぎると1件だけ接続を試し、何らかのHTTP応答があれば通常に戻します。失敗した場合は期間を倍にして`max_open_secs`（既定600）まで延ばします。失敗はリクエスト単位で数え、接続失敗後の再試行の失敗は数えません。`max_hosts`（既定4096）は保持するホスト数の上限です。省略時は無効です。遮断で即失敗した要求はfetchエラー分類`breaker`として集計し、`media_proxy_connect_breaker_events_total`の`event`は`opened`・`probe`・`blocked`・`closed`の4種類です。遮断していたホストが応答して通常に戻ると、`connect breaker closed`ログに遮断していた秒数（`blocked_secs`）と遮断回数（`open_count`）を出力します。`periodic_stats`の`connect_breaker_open_hosts`は遮断中のホスト数です。

`host_throttle`を設定した場合、通常時の送信は制限せず、429を返したホストだけサーキットブレーカーの対象にします。`requests_per_second`と`burst`は回復中の送信レートとバースト上限です。`max_wait_ms`はFIFOキューで待機できる通常の上限で、5秒・10秒のクールダウンをジッター込みで待てる`15000`を推奨します。`max_hosts`は保持するホスト状態数、`queue_capacity`はホストごとの最大待機数です。`queue_capacity`を省略した場合は64です。新しいクールダウンを開始する429ごとにレートを半減（下限0.25件/秒）しますが、同じクールダウン中に到着した並行429は重複カウントしません。有効な`Retry-After`があればその期間は送信を停止し、0秒または期限切れの場合は5〜60秒の指数バックオフとジッターを使用します。クールダウン開始ログには上流の`Retry-After`、`RateLimit`、`X-RateLimit`、CDN識別ヘッダーも記録します。クールダウン終了後は送信を直列化し、3件連続で成功すると通常状態へ復帰します。クールダウン中に届いた成功応答は429より前に送った要求の結果なので、この件数に数えません。

`recovery_drain_rate_per_second`を0より大きくすると、通常状態へ復帰した時点でキューに残っていたリクエストを一斉に送らず、この速さ（`recovery_drain_burst`件までのバースト）で順に送ります。キューが空になるまでは新しく来たリクエストも同じ順番に並びます。待機上限までに順番が来ない場合やキューが満杯の場合は、拒否せずにそのまま送信します。省略時の0では従来どおり一斉に送ります。`recovery_drain_burst`の既定値は5です。`host_throttle_window`の`drain_waited`はこのペースで送った件数、`drain_fail_open`は待ちきれずにそのまま送った件数です。

`fail_open_on_wait_timeout`を`true`にすると、429による回復中に待機上限と期限直前の最終送信枠まで待っても送信できなかった要求を、503にせずそのまま上流へ送信します。初回、429後の再試行、接続再試行のいずれの待機にも適用し、staleの確認と回復待ちはこれまでどおり先に行います。送信した結果が429ならstaleがなければ502になります。429のクールダウンがまだ終わっていない場合は、送ってもほぼ429になるため送信せず503を返します。また、この送信は1つの要求につき1回までです。省略時の`false`では従来どおり503を返します。`host_throttle_window`の`fail_open_sends`はこの理由で送信した件数、`fail_open_2xx`・`fail_open_429`はその応答結果、`periodic_stats`の`throttle_wait_fail_open`は全ホストの件数です。

上流が429を返した場合、Rangeリクエストを除いて、最初に期限切れレスポンスキャッシュを確認し、利用できなければクールダウンを待って1回だけ再試行します。`host_throttle`が無効な場合も`Retry-After`または既定のクールダウンを待機します。通常のキュー待機上限に達した場合もstaleを優先し、利用できなければリクエスト全体の残り期限まで待機を継続します。その待機にも入れない場合は、上流接続用の時間を残した範囲で、通常キューとは独立したホスト別1並列の最終送信枠を試します。最終送信枠も上流クールダウンを迂回しません。開始レートは設定上限とリアクティブレートの低い方に制限し、Shadowに有効サンプルが1,000件以上あり429エピソードを1回以上観測済みの場合は、さらにShadow安全レート以下へ制限します。

60秒ごとの`periodic_stats`ログでは`upstream_429_rescue_attempts`、`upstream_429_retry_saved`、`upstream_429_stale_saved`、`upstream_429_unrescued`で429救済結果を確認できます。最終送信枠は`throttle_deadline_fallback_attempts`、`throttle_deadline_fallback_acquired`、`throttle_initial_wait_timeouts`、`throttle_429_retry_wait_timeouts`、`throttle_connect_retry_wait_timeouts`で、取得成功と待機段階別の失敗を確認できます。

`observation_hosts`にホスト名を指定すると、`observation_interval_ms`（既定10000ms）ごとに`host_throttle_window`ログを出力します。ログにはホスト別の上流送信数、2xx・429・その他応答数、制御下通過数、拒否数、合計待機時間、現在・最大キュー深度、現在レート、トークン数、クールダウン残時間、回復状態が含まれます。通信・応答・待機・拒否がなくキューも空の観測窓は出力しません。空配列の場合は出力しません。

`proactive_hosts`には予防制御を行うホストと設定をマップ形式で指定します。キーはscheme・path・portを含まないホスト名で、大文字小文字を区別せず完全一致します。ワイルドカードや暗黙のサブドメイン一致は行いません。対象ホストは`observation_hosts`にも自動追加されます。学習したレートとburstによる仮想Token Bucketで要求をPass・Wait・Rejectに判定し、Wait判定だけ実際に待機させます。予測待機がリクエスト期限または`max_wait_ms`を超える場合は仮想Rejectとして扱い、予防制御では待たせず送信します。その他の仮想Reject判定もfail-openで送信し、予防制御によってリクエストを拒否しません。待機後も既存のリアクティブ429制御が適用されます。

仮想Wait・Reject判定となったとき、変換後キャッシュまたはsource cacheにstaleがあれば、待機・上流送信を行わずstaleを返します。Wait判定で予約した仮想トークンは返却します。staleで応答したリクエストはエラーとして集計しません。Rangeリクエストは対象外で、判定後にstaleが失われていた場合は従来どおり送信します。`host_throttle_window`の`stale_instead_of_wait`・`stale_instead_of_reject`は、判定別にstaleで代替した件数です。これらは流量制御メトリクスの`passed`・`waited`・`rejected`には含めません。

上流429を受けたホストのクールダウン・回復中は、予防制御の対象かどうかにかかわらず、staleがあれば待機・上流送信を行わずstaleを返します。staleがなければ従来どおり回復キューで待機します。`host_throttle_window`の`stale_instead_of_cooldown`は、この理由でstaleを返した件数です。

`host_throttle.proactive_state_path`にJSONファイルの保存先を指定すると、学習状態を永続化します。省略または`null`の場合は無効です。観測周期（`observation_interval_ms`）ごとと正常終了時に、安全レート・推定上限・burst・学習カウンター・回復用サンプル・回復タイマーを保存します。保存は一時ファイルへの書き込みと同期後の置換で行います。異常終了時には最後の保存以降の学習が失われる場合があります。

再起動時は設定済みホストの有効な状態を復元し、`proactive_learning_restored`を出力します。停止中の時間は無429の学習時間に含めず、保存時点のタイマーから再開します。仮想トークンは0から開始し、実リクエストのキューやリアクティブ制御状態は復元しません。ファイル未作成時は設定の初期値を使います。破損・未対応バージョン・設定の安全境界に合わない状態は警告して初期値へフォールバックします。保存失敗も警告し、リクエスト処理は継続します。

運用設定例の保存先は`/var/lib/media-proxy/proactive-state.json`です。コンテナ再作成後も残るよう、`compose.example.yml`の`proactive-state`ボリュームと同等の永続マウントを用意してください。実行ユーザーに保存先ディレクトリの書き込み権限が必要です。同じファイルを複数process・replicaで共有しないでください。初回導入時は既存のメモリ上の学習値を自動移行できないため、設定の初期値から開始します。

```json
"proactive_hosts": {
  "media.example.com": {
    "initial_requests_per_second": 2.0,
    "min_requests_per_second": 0.5,
    "max_requests_per_second": 8.0,
    "burst": 5,
    "decrease_factor": 0.7,
    "increase_step": 0.1,
    "increase_interval_secs": 60,
    "quiet_period_secs": 120
  }
}
```

Pass側429のエピソード開始時は仮想レートとburstへ`decrease_factor`を乗算し、レートは`min_requests_per_second`を下限とします。推定上限も429が発生したレートの90%以下へ引き下げます。Pass側429なしで`quiet_period_secs`が経過し、観測窓の仮想需要が現在レートの80%以上、または仮想待機・拒否が発生した窓を3回確認した場合だけ、`increase_interval_secs`間隔でレートを`increase_step`ずつ推定上限まで増加させます。仮想的に即時通過して実際に2xxとなった応答がない窓では増加しません。`initial_requests_per_second`と`burst`は初期値、`initial_estimated_limit`は推定上限の初期値（省略時は設定上限）、`min_requests_per_second`と`max_requests_per_second`は学習の安全境界です。

burstの目標は直近300個の有効な1秒要求数のp95に25%の余裕を加えた値です。回復サンプルが`recovery_min_samples`以上、Reject率が`target_reject_ratio`超、Wait/Reject側2xxの根拠あり、かつPass側429なしで`burst_recovery_quiet_period_secs`が経過すると、目標まで`burst_increase_step`ずつ拡張します。需要低下による縮小とPass側429による縮小も行います。burstが目標を満たしてもReject圧力が残り、Pass側429なしで`rate_recovery_quiet_period_secs`（既定24時間）が経過し、Wait側の短期停止中でなければ、推定上限を`estimated_limit_increase_step`ずつ引き上げます。

需要低下によるburst縮小は、有効な1秒要求数サンプルが60個以上あり、観測目標が現在のburstより3以上低い状態が`burst_decrease_observation_secs`（省略時1800秒）継続した場合だけ、1段階ずつ行います。設定値は正整数です。既存の安定期間・調整間隔の条件も満たす必要があります。サンプル不足・目標の回復・burst拡張・Pass側429で継続判定をリセットし、縮小後も次の縮小には改めて継続時間を要求します。Pass側429による即時縮小はこの待機の対象外です。

低目標の継続時間は保存・復元し、停止中の時間は加算しません。旧形式の保存データに継続時間がない場合は未観測から開始します。診断ログでは`burst_decrease_blockers`に縮小阻害条件を記録し、`burst_decrease_observation_period`は継続時間不足、`burst_target_not_low`は目標との差が不十分であることを示します。縮小判定の`insufficient_burst_samples`は60個未満を意味します。`burst_decrease_pending`・`burst_decrease_remaining_secs`・`burst_decrease_observation_secs`で継続判定中か、残り時間と設定値を確認できます。

推定上限の探索は小幅な段階探索とし、引き上げた上限にsafe rateが到達してから、`rate_probe_observation_secs`（既定3600秒）以上かつ新規shadow判定が`rate_probe_min_samples`（既定1000件）以上となるまで、次の上限引き上げを行いません。両設定は省略でき、指定時は正整数が必要です。観測サンプルは到達後のPass・Wait・Reject判定の合計で、引き上げ前のサンプルは含めません。burst調整による回復サンプルのリセットとは独立して数えます。初回探索にはこの観測待ちはありません。推定上限までの通常レート回復やburst調整の条件は変更しません。

到達待ち・観測中の状態は保存し、停止中の時間は観測時間に加算しません。旧形式の保存データに観測状態がない場合は初回探索として扱います。Pass側429では従来どおり減速し、観測状態を破棄して24時間の回復停止へ戻ります。発生時のレートと探索上限は既存の`upstream_429`理由の変更ログに残ります。

診断ログの`rate_limit_blockers`には`rate_probe_target_pending`（safe rateの探索上限到達待ち）、`rate_probe_observation_period`（到達後の観測時間不足）、`insufficient_rate_probe_samples`（新規判定数不足）を追加します。`rate_probe_active`・`rate_probe_target_pending`・`rate_probe_remaining_secs`・`rate_probe_new_samples`・`rate_probe_min_samples`・`rate_probe_observation_secs`で状態と必要条件を確認できます。

Wait側429はPass側の24時間時計をリセットしません。各ホスト設定の`wait_429`で、Wait側応答だけを対象とする短期判定を設定します。既定値は`window_secs=300`、`min_samples=20`、`max_ratio=0.05`、`consecutive_threshold=3`、`pause_secs=300`です。Wait側429を受信した時点で、直近の観測窓の応答数が20件以上かつ429率が5%以上、またはWait側応答の429が3連続なら、推定上限の回復を5分停止します。窓は1秒単位のバケットで集計します。停止条件を満たす後続のWait側429で期限を延長しますが、非429応答では延長しません。Wait側の非429応答、または観測窓全体にWait応答がなくなった場合に連続数をリセットします。burst回復と、既存の推定上限までの通常レート回復はこの短期停止の対象外です。Reject側429は回復時計に影響させません。

`wait_429`は省略・部分指定ができ、省略したフィールドは既定値を使います。`window_secs`は1〜3600秒、`pause_secs`は1〜86400秒、サンプル数と連続数は正整数、`max_ratio`は0超1以下です。閾値は初期値であり、Wait側の実測値に合わせて調整できます。短期窓・連続数・停止残時間も保存し、再起動で停止を解除しません。旧形式の保存ファイルは読み込み可能で、旧来のPass/Wait共通時計に代えて保存済みのPass側429時計を引き継ぎます。

実効レート、推定上限、burstが変化した場合は`proactive_learning_adjusted`ログを出力します。`old_safe_rate`、`new_safe_rate`、`old_estimated_limit`、`new_estimated_limit`、`old_burst`、`new_burst`、`confidence`、`sample_count`、`qualified_sample_count`、`qualified_windows_since_increase`、`rate_limit_episodes`、`reason`で変更内容と理由を確認できます。`confidence`は総要求数ではなく、上記の負荷条件を満たした窓で仮想的に即時通過し、実際に2xxとなった`qualified_sample_count`を観測量として計算します。`host_throttle_window`の`shadow_passed`、`shadow_passed_2xx`、`shadow_waited`、`shadow_rejected`は即時通過、即時通過後の2xx、待機後通過、拒否になる仮想判定数です。`shadow_wait_ms`は予測待機時間の合計、`shadow_queue_peak`は仮想最大待機数、`shadow_rate_per_second`と`shadow_tokens`は現在の学習状態です。

回復条件の診断は`proactive_recovery_deferred`ログで確認できます。要求・2xx応答・429応答のある観測窓で、ホストごとに最大60秒に1回出力します。`phase=before_adjustment`は学習値を変更する前の判定です。`burst_blockers`はburst拡張、`rate_limit_blockers`は推定上限の引き上げ、`safe_rate_blockers`は現在レートの回復を妨げる条件をカンマ区切りですべて列挙します。`eligible`はその時点で阻害条件がないことを示し、変更の実行結果は`proactive_learning_adjusted`で確認します。

主な理由は`quiet_period`（Pass側429後の安定期間不足）、`insufficient_recovery_samples`（回復サンプル不足）、`reject_pressure_below_target`（Reject率が目標を超えていない）、`no_constrained_2xx`（Wait/Reject側の2xx根拠なし）、`insufficient_burst_samples`（burstサンプル10個未満）、`burst_429_quiet_period`（burst回復用の無Pass側429期間不足）、`rate_429_quiet_period`（rate回復用の無Pass側429期間不足）、`wait_429_short_term_pause`（Wait側429の短期停止中）、`burst_recovery_pending`（burst拡張を優先）、`burst_target_reached`（観測burst目標に到達）、`estimated_limit_reached`（現在レートが推定上限に到達）、`max_rate_reached`（設定上限に到達）です。通常のレート回復では`no_passed_2xx`、`no_load_evidence`、`insufficient_qualified_windows`、`increase_interval`も記録し、burst調整の間隔不足は`burst_adjustment_interval`で示します。

`host_throttle_window`の`shadow_passed_responses`・`shadow_waited_responses`・`shadow_rejected_responses`は判定別の上流応答数、`shadow_passed_429`・`shadow_waited_429`・`shadow_rejected_429`はそのうちの429数です。判定時と応答時の窓が異なる場合もあるため、429率は要求判定数ではなく応答数を分母にします。短期窓の状態と設定は`proactive_recovery_deferred`の`wait_response_count`・`wait_429_count`・`wait_429_ratio`・`wait_429_consecutive`・`wait_429_pause_remaining_secs`・`wait_429_window_secs`・`wait_429_min_samples`・`wait_429_max_ratio`・`wait_429_consecutive_threshold`・`wait_429_pause_secs`で確認できます。

ログには現在・必要サンプル数、Reject率と目標、制限対象の2xx数、burst目標、適格窓数、負荷根拠、および`quiet_remaining_secs`・`burst_quiet_remaining_secs`・`rate_quiet_remaining_secs`・`burst_adjustment_remaining_secs`・`increase_remaining_secs`を併記します。複数の阻害条件がある場合は、一つのタイマーが満了しても他の条件を満たすまで回復しません。直前にburst拡張した場合は回復サンプルをリセットするため、同じ窓での推定上限の引き上げは行いません。

上流の404/410は正規化した元URL単位でネガティブキャッシュされ、異なる画像変換からの再取得も抑止します。期限切れエントリは返さず、Rangeリクエストと429を含むその他のステータスは保存しません。ヒットはリクエストログと`media_proxy_cache_requests_total`の`result=negative`、保持件数は定期統計ログの`negative_cache_entries`で確認できます。

### OTLP基本メトリクス

`otlp_metrics_endpoint` を設定すると、以下のメトリクスをOTLP/HTTPで送信します。時間の単位は秒です。ステータス属性は `status_class` (`1xx`〜`5xx`、`other`) のみで、URL、ドメイン、IP、キャッシュキー、エラー詳細は属性に含めません。

時間Histogramのbucket上限は、0〜10msを1ms刻み、10〜100msを10ms刻み、100〜300msを50ms刻み、300ms〜1秒を100ms刻み、1〜5秒を500ms刻み、5〜10秒を1秒刻みにします。10秒超は`12.5`、`15`、`20`、`25`、`35`、`50`、`75`、`100`、`150`、`250`秒です。

| メトリクス                                 | 種別          | 内容                                           |
| ------------------------------------------ | ------------- | ---------------------------------------------- |
| `media_proxy_requests_total`               | Counter       | 完了リクエスト累積数（最終ステータスクラス別） |
| `media_proxy_errors_total`                 | Counter       | エラー累積数（最終ステータスクラス別）         |
| `media_proxy_caller_domain_requests_total` | Counter       | callerドメイン・成否別リクエスト累積数         |
| `media_proxy_target_domain_requests_total` | Counter       | targetドメイン・成否別リクエスト累積数         |
| `media_proxy_requests_active`              | UpDownCounter | 処理中リクエスト数                             |
| `media_proxy_upstream_responses_total`     | Counter       | 上流レスポンス累積数（ステータスクラス別）     |
| `media_proxy_request_duration`             | Histogram     | リクエスト合計レイテンシ                       |
| `media_proxy_url_check_duration`           | Histogram     | URL／ポリシーチェック時間                      |
| `media_proxy_download_wait_duration`       | Histogram     | ダウンロード枠待機時間                         |
| `media_proxy_upstream_ttfb_duration`       | Histogram     | 上流TTFB                                       |
| `media_proxy_upstream_body_duration`       | Histogram     | 上流body受信時間                               |
| `media_proxy_cpu_wait_duration`            | Histogram     | CPU枠待機時間                                  |
| `media_proxy_decode_duration`              | Histogram     | decode時間                                     |
| `media_proxy_encode_duration`              | Histogram     | encode時間                                     |

キャッシュ結果の属性 `result` は `hit`、`miss`、`joined`、`bypass`、`stale`、`negative`、`evicted` の7種類です。`evicted`は過去24時間以内に容量不足で追い出されたキーが再び要求され、上流取得へ進んだことを示します。60秒ごとのINFO統計ログでは`cache_capacity_evictions`が追い出し件数、`cache_evicted_reaccesses`が追い出し後の上流再取得件数です。変換後キャッシュのヒット率は `media_proxy_cache_requests_total` から `(hit + joined) / (hit + joined + miss + evicted)` で算出します。GaugeはOTLP送信間隔ごとに更新されます。

| メトリクス                                        | 種別      | 内容                                   |
| ------------------------------------------------- | --------- | -------------------------------------- |
| `media_proxy_cache_requests_total`                | Counter   | キャッシュ結果別リクエスト累積数       |
| `media_proxy_cache_entries`                       | Gauge     | キャッシュエントリ数                   |
| `media_proxy_cache_bytes`                         | Gauge     | キャッシュ使用バイト数                 |
| `media_proxy_cache_capacity_bytes`                | Gauge     | キャッシュ容量上限                     |
| `media_proxy_cache_capacity_evictions_total`      | Counter   | 容量超過によるeviction累積数           |
| `media_proxy_cache_expired_evictions_total`       | Counter   | 有効期間超過によるeviction累積数       |
| `media_proxy_source_cache_requests_total`         | Counter   | source cache参照結果別累積数           |
| `media_proxy_source_cache_writes_total`           | Counter   | source cache書込み結果別累積数         |
| `media_proxy_source_cache_rescues_total`          | Counter   | source stale救済結果・理由別累積数     |
| `media_proxy_source_cache_disk_read_bytes_total`  | Counter   | source cacheのdisk読込み累積バイト数   |
| `media_proxy_source_cache_disk_write_bytes_total` | Counter   | source cacheのdisk書込み累積バイト数   |
| `media_proxy_source_cache_expired_removals_total` | Counter   | 期限切れsource entryの削除累積数       |
| `media_proxy_singleflight_active`                 | Gauge     | singleflight処理中件数                 |
| `media_proxy_static_requests_total`               | Counter   | `/static.webp`のキャッシュ結果別累積数 |
| `media_proxy_downloads_active`                    | Gauge     | ダウンロード同時処理数                 |
| `media_proxy_downloads_limit`                     | Gauge     | ダウンロード同時処理上限               |
| `media_proxy_cpu_active`                          | Gauge     | CPU同時処理数                          |
| `media_proxy_cpu_limit`                           | Gauge     | CPU同時処理上限                        |
| `media_proxy_buffer_used_bytes`                   | Gauge     | 処理中バッファ使用量                   |
| `media_proxy_buffer_limit_bytes`                  | Gauge     | 処理中バッファ上限                     |
| `media_proxy_buffer_wait_duration`                | Histogram | バッファ予算セマフォ待機時間           |

source cache参照結果の`result`は`fresh`、`stale`、`miss`、`error`、書込み結果は`accepted`、`rejected`です。source stale救済は`result=served|failed`と`reason=dns|network|throttle|429|5xx|body`で記録します。URLやホスト名は属性に含めません。

出力形式の属性 `format` は `jpeg`、`png`、`webp`、`avif`、`other` の5種類です。圧縮率は `media_proxy_output_bytes_total / media_proxy_input_bytes_total`、パススルー率は `media_proxy_passthrough_total / media_proxy_requests_total` で算出します。処理エラーの `category` は `decode`、`encode`、`policy`、`size`、`internal`、fetchエラーは `dns`、`connect`、`timeout`、`reset`、`body`、`throttle`、`breaker`、`other` の固定分類です。流量制御結果の`result`は`passed`、`waited`、`rejected`の3種類です。

| メトリクス                                                            | 種別      | 内容                                 |
| --------------------------------------------------------------------- | --------- | ------------------------------------ |
| `media_proxy_outputs_total`                                           | Counter   | 出力形式別累積数                     |
| `media_proxy_input_bytes_total`                                       | Counter   | 処理入力バイト累積数                 |
| `media_proxy_output_bytes_total`                                      | Counter   | 処理出力バイト累積数                 |
| `media_proxy_passthrough_total`                                       | Counter   | パススルー累積数                     |
| `media_proxy_processing_errors_total`                                 | Counter   | 画像処理・ポリシーエラー分類別累積数 |
| `media_proxy_fetch_errors_total`                                      | Counter   | fetchエラー分類別累積数              |
| `media_proxy_host_throttle_requests_total`                            | Counter   | 流量制御結果別の累積数               |
| `media_proxy_host_throttle_wait_duration`                             | Histogram | 流量制御の待機時間                   |
| `media_proxy_fetch_retry_attempts_total`                              | Counter   | fetchリトライ累積数                  |
| `media_proxy_fetch_retry_successes_total`                             | Counter   | fetchリトライ成功累積数              |
| `media_proxy_connect_breaker_events_total`                            | Counter   | 接続ブレーカーのイベント別累積数     |
| `media_proxy_upstream_429_rescue_outcomes_total`                      | Counter   | 上流429救済結果別累積数              |
| `media_proxy_host_throttle_deadline_fallback_outcomes_total`          | Counter   | 最終送信枠結果別累積数               |
| `media_proxy_dns_cache_requests_total`                                | Counter   | DNSキャッシュ結果別累積数            |
| `media_proxy_dns_cache_entries`                                       | Gauge     | DNSキャッシュエントリ数              |
| `media_proxy_dns_cache_capacity_entries`                              | Gauge     | DNSキャッシュエントリ上限            |
| `media_proxy_stale_served_total`                                      | Counter   | staleキャッシュ提供累積数            |
| `media_proxy_animations_total`                                        | Counter   | アニメーション処理累積数             |
| `media_proxy_animation_frames_total`                                  | Counter   | アニメーション処理フレーム累積数     |
| `media_proxy_animation_input_bytes_total`                             | Counter   | アニメーション入力バイト累積数       |
| `media_proxy_animation_output_bytes_total`                            | Counter   | アニメーション出力バイト累積数       |
| `media_proxy_uptime`                                                  | Gauge     | プロセス起動からの経過秒数           |

DNSキャッシュ結果の属性 `result` は `hit`、`stale`、`miss` の3種類です。
上流429救済結果の属性`result`は`retry_success`、`stale`、`unrescued`の3種類です。
最終送信枠結果の属性`result`は`acquired`、`initial_timeout`、`429_retry_timeout`、`connect_retry_timeout`、`fail_open`の5種類です。`fail_open`は待機できなかった要求を`fail_open_on_wait_timeout`によりそのまま送信した件数です。

`media_proxy_host_throttle_requests_total`、`media_proxy_host_throttle_wait_duration`、`media_proxy_upstream_429_rescue_outcomes_total`、`media_proxy_host_throttle_deadline_fallback_outcomes_total`には、宛先ホストを表す属性`host`を付けます。`host_throttle.proactive_hosts`または`host_throttle.observation_hosts`に指定したホストだけホスト名を使い、それ以外は`other`にまとめます。

### ドメイン構造化ログ

リクエストサマリの `request` ログには、ログ分析に利用できる以下のフィールドを出力します。

| フィールド            | 内容                                                           |
| --------------------- | -------------------------------------------------------------- |
| `caller_domain`       | `Origin`のドメイン。未指定時は`Referer`、両方なければ`unknown` |
| `target_domain`       | `url`パラメータの取得対象ドメイン。不正URLは`invalid`          |
| `final_target_domain` | リダイレクト後に最後に試行した取得対象ドメイン                 |
| `error`               | HTTP 4xx／5xxまたはプロキシ処理エラーの場合は`true`            |

ドメインは小文字へ正規化し、ポート、パス、クエリを含めません。IPv4／IPv6アドレスは生値を記録せず、`ip`として集約します。`Origin`と`Referer`は欠落・偽装可能な申告値であり、認証やアクセス制御には使用しません。

### Alloy

`compose.example.yml` は、media-proxyとAlloyを同じComposeプロジェクトで起動します。source cacheは`source-cache` named volumeへ永続化します。Prometheusは既存インスタンスを使用し、GrafanaはこのComposeでは起動しません。

既存Prometheusはremote-write receiverを有効にして起動してください。

```text
--enable-feature=remote-write-receiver
```

既定ではAlloyから `http://host.docker.internal:9090/api/v1/write` へメトリクスを送ります。`config/config.json` のOTLP設定は、同じComposeネットワーク内のAlloyを指定します。

```json
{
  "otlp_metrics_endpoint": "http://alloy:4318/v1/metrics",
  "otlp_export_interval_ms": 5000
}
```

既存設定の他の項目は変更せず、上記2項目だけを反映してください。環境に合わせてPrometheus接続先を指定して起動します。

```fish
set -lx PROMETHEUS_REMOTE_WRITE_URL http://host.docker.internal:9090/api/v1/write
docker compose -f compose.example.yml up -d
```

`server` とAlloyは同じComposeネットワークに参加するため、OTLPポート4318をホストへ公開する必要はありません。Grafanaダッシュボードは既存Prometheusだけをデータソースとして使用します。Alloyの管理画面だけが `127.0.0.1:12345` に公開され、OTLP受信ポートはComposeネットワーク内に限定されます。

### Grafana provisioning

外部Grafanaに以下の環境変数を設定します。

| 環境変数         | 内容                                 |
| ---------------- | ------------------------------------ |
| `PROMETHEUS_URL` | Grafanaから到達できるPrometheusのURL |

次のディレクトリをGrafanaコンテナへread-onlyでマウントします。

| リポジトリ内のパス                               | Grafanaコンテナ内のパス                   |
| ------------------------------------------------ | ----------------------------------------- |
| `observability/grafana/provisioning/datasources` | `/etc/grafana/provisioning/datasources`   |
| `observability/grafana/provisioning/dashboards`  | `/etc/grafana/provisioning/dashboards`    |
| `observability/grafana/dashboards`               | `/var/lib/grafana/dashboards/media-proxy` |

provisioning後は `Media Proxy` フォルダーに `Media Proxy Overview` ダッシュボードが作成されます。既定範囲は直近30分、更新間隔は5秒です。RPS、エラー率、レイテンシ、キャッシュ、リソース使用量、上流障害、ホスト別の流量制御結果と429による表示失敗、接続ブレーカー、出力形式、Prometheusで集計したドメインTop 10を表示します。`Telemetry freshness` が30秒を超えるか `No data - check media-proxy / Alloy` になった場合は、media-proxyまたはAlloyからの送信停止を確認してください。

## media-proxy.jiskey.dev 向け運用設定

`config.media-proxy.jiskey.dev.json` にIntel N95 (4コア, RAM 8GB) で稼働するmedia-proxy.jiskey.dev向けの運用設定を用意しています。主な設定:

**キャッシュ**
- **`cache_max_bytes`: 2GiB** — 変換後キャッシュ（メモリ）の容量
- **`cache_ttl_secs`: 43200 / `cache_stale_max_secs`: 86400** — 12時間は通常のヒット、その後24時間は上流障害時のstaleとして使う
- **`source_cache_capacity_bytes`: 25GiB** — 変換前レスポンスを永続volumeのディスクキャッシュへ保存する
- **`source_cache_ttl_secs`: 43200 / `source_cache_stale_secs`: 86400** — 12時間は上流へ再取得せず再変換し、その後24時間は上流障害時の救済に使う
- **`negative_cache_404_ttl_secs`: 3600 / `negative_cache_410_ttl_secs`: 86400** — 存在しない画像の再取得を抑える

**上流への接続**
- **`timeout`: 30000 / `connect_timeout_ms`: 10000** — リクエスト全体と接続のタイムアウト
- **`dns_cache_max_entries`: 4096** — 多数の連合先ホストを保持し、DNSキャッシュの回転を抑える
- **`max_concurrent_downloads`: 128 / `inflight_buffer_budget_bytes`: 512MB** — 同時ダウンロード数と、その合計バイト予算
- **`passthrough_max_bytes`: 5MiB** — 変換が不要な画像を再エンコードせずに返す上限
- **`connect_breaker`** — 接続できないホストへの要求を、3回連続の失敗で60秒（最大600秒）すぐ失敗させる

**429対策（`host_throttle`）**
- **`requests_per_second`: 8.0 / `burst`: 16 / `max_wait_ms`: 15000 / `queue_capacity`: 256** — 429を受けたホストの回復中の送信レートと待機の上限
- **`recovery_drain_rate_per_second`: 2.5 / `recovery_drain_burst`: 5** — 回復後にキューにたまった要求を少しずつ送る
- **`fail_open_on_wait_timeout`: true** — 待機上限まで送れなかった要求を、クールダウンが終わっていれば503にせず送る
- **`observation_hosts`** — 429の多い`media.misskeyusercontent.com`と`opengraph.githubassets.com`を観測し、メトリクスでもホスト名を出す
- **`proactive_hosts`** — `media.misskeyusercontent.com`に予防型の流量制御を適用する。学習状態は`proactive_state_path`（`/var/lib/media-proxy/proactive-state.json`）に保存する

元画像キャッシュと学習状態の保存先は、`compose.example.yml`の`source-cache`・`proactive-state`ボリュームのように永続化してください。

使い方:

```bash
cp config.media-proxy.jiskey.dev.json config.json
```

## CHANGELOG

### Step 1: check_urlのDNS解決を非同期化

- `to_socket_addrs()`(同期DNS)を`tokio::net::lookup_host`+タイムアウト(1.5秒)に置換
- ネットワークポリシー(allowed/blocked_networks, blocked_hosts)の起動時パースをArc化
- DNSキャッシュ(TTL 60秒、上限1024件)を導入

### Step 2: フェーズ別計測とtracingへの移行

- `println!`ベースのログを`tracing`+`tracing-subscriber`(env-filter)に移行
- 1リクエスト1行のサマリログ(check/download/decode/encode各所要時間、cache状態、passthrough)
- encode_animにフレーム数・入出力バイト数のログを追加
- Timer構造体を削除

### Step 3: セマフォ取得順序の変更とメモリ保護

- セマフォ取得をload_all(ダウンロード)の前に移動(メモリを抱えたままセマフォ待ちを解消)
- 許可数をnum_cpus+1に(ヘルスチェック等の軽量リクエスト用に1枠確保)
- with_capacityの初期確保をmin(len_hint, 8MB)に制限
- max_size既定値を256MB→32MBに変更

### Step 4: レスポンスキャッシュと重複リクエストの合流

- エンコード済みレスポンスのLRUキャッシュ(バイト数上限管理、TTL付き)
- singleflight(同一キーの同時リクエストを1つの処理に合流)
- キャッシュヒット時はセマフォ・ダウンロード・エンコードをすべてスキップ

### Step 5: 不要な再エンコードの回避(パススルー)

- webp/png/jpeg/gifかつbadge/static無かつ寸法が目標以下かつサイズが閾値以下なら元バイト列をそのまま返却
- デコード・リサイズ・再エンコードを丸ごとスキップ(画質劣化なし)

### Step 6: DNS解決の一本化とネガティブキャッシュ

- reqwest::dns::Resolveを実装し、check_urlと実フェッチのDNS解決を同一キャッシュで一本化
- 解決失敗のネガティブキャッシュ(既定10秒)で、落ちているドメインへの連続タイムアウトを防止

### Step 7: エンコード設定のチューニングと整合

- encode_animのWebPConfigにquality/methodを反映(従来は既定値で設定を無視)
- jpeg_quality(既定85)を新設し、webp_qualityの流用を廃止
- webp_method(既定4)を新設し、静止画・アニメ両方に反映

### 本番ログでの効果確認の観点

- **キャッシュヒット率**: `cache=hit` の割合。重複率72%の環境で50%超が目標
- **パススルー率**: `passthrough=true` の割合。絵文字リクエスト(55%)の大半が該当する見込み
- **encode_animの所要時間**: `anim=true` のリクエストの `encode_ms` 分布
- **1秒超スタック件数**: `check_ms` + `wait_ms` + `ttfb_ms` + `body_ms` が1000を超えるリクエスト数(DNS一本化+ネガティブキャッシュで激減する見込み)
- **定期統計ログ**: 60秒ごとの `periodic_stats` で `dl_active`, `cpu_active`, `buf_used_mb` の推移を確認

### Step 8: DNSキャッシュの安定性強化

- configurable TTL(dns_ttl_secs既定300秒)・タイムアウト(dns_timeout_ms既定4000ms、1回リトライ)
- タイムアウト由来のネガティブキャッシュTTLを短く(2秒)、確定的失敗は既定10秒
- stale-while-error(元TTLの10倍まで古い成功エントリを再利用)
- singleflightをbroadcast方式に変更(Mutex/awaitの排他回避)

### Step 9: フェーズ計測の細分化(download → wait/ttfb/body)

- download_ms を wait_ms(セマフォ待ち)・ttfb_ms(req.send→最初のレスポンス)・body_ms(ボディ全受信)に3分割
- ネットワーク遅延とリソース待ちの切り分けが容易に

### Step 10: セマフォの責務分離(ダウンロード直列化の解消)

- ダウンロードpermit(max_concurrent_downloads既定24): req.send前〜load_all完了まで保持
- バイト予算(inflight_buffer_budget_bytes既定256MB): load_all前に予約、エンコード完了後に解放
- CPUセマフォ(num_cpus): spawn_blocking直前〜完了まで保持
- 従来の単一セマフォ(DL+CPU共用)による head-of-line blocking を解消

### Step 11: 定期統計ログ(60秒間隔)

- 60秒ごとに `periodic_stats` をINFOログ出力
- requests/errors/cache_hits/cache_misses(期間カウンタ、リセット型)
- dl_active/cpu_active/buf_used_mb(瞬時値)
- cache_entries/cache_bytes/dns_entries(瞬時値)

### Step 12: clippy修正・README更新

- type_complexity警告をDnsResult型エイリアスで解消
- len_without_is_empty警告をpub(crate)で回避
- 設定項目一覧・CHANGELOGを最新化

### Step 13: fetchエラーの完全可視化

- `classify_reqwest_error` で reqwest::Error を connect/timeout/dns/reset/body/other に分類
- サマリログに `fetch_err=` フィールド追加(正常時は `-`)
- `req.send()` 失敗時に `X-Proxy-Error` ヘッダ付与・`error=true` に修正(従来はerror=falseで原因不明だった)
- `load_all` ボディ受信エラーも同様に分類
- periodic_stats に `ferr_connect`/`ferr_timeout`/`ferr_dns`/`ferr_reset`/`ferr_body`/`ferr_other` カウンタ追加
- サマリログに `dns_v4`/`dns_v6` フィールド追加(DNS解決結果のv4/v6アドレス数)

### Step 14: connect_timeoutと接続リトライ

- `connect_timeout_ms`(既定3000)でTCP接続タイムアウトを全体タイムアウトより短く設定
- 接続段階の失敗(is_connect/is_timeout)時に `fetch_retry_delay_ms`(既定500ms)待って1回リトライ
- Rangeリクエスト・ボディ受信中エラー・4xx/5xxはリトライしない
- 2回目のsendには残り時間ベースのタイムアウトを適用(全体 `timeout` を超えない)
- サマリログに `retried=true/false`、periodic_stats に `retry_attempts`/`retry_saved` を追加

### Step 15: HTTP/2有効化とHTTPバージョン計測

- reqwestの `http2` featureを有効化(rustls + ALPNによる自動h2ネゴシエーション)
- サマリログに `http=2/1.1/1.0` フィールド追加
- periodic_stats に `http1_responses`/`http2_responses` カウンタ追加
- HTTP/2により同一ホストへのTCP接続が1本に多重化され、CGNセッション消費を抑制

### Step 16: 仕上げ

- README更新: DS-Lite環境ガイダンス・切り分け表・効果確認観点を追記

## DS-Lite / CGN 環境での既知の問題

DS-Lite方式(IPv4 over IPv6)でCGN(Carrier-Grade NAT)を経由する環境では、CGNのNATセッション枯渇により**新規TCP接続(SYN)だけが間欠的に失敗**する現象が発生することがあります。既存接続は影響を受けません。

本プロキシでは以下の設定で緩和できます:

| 設定                        | 効果                                              |
| --------------------------- | ------------------------------------------------- |
| `connect_timeout_ms: 3000`  | 接続タイムアウトを短くし、リトライの余地を確保    |
| `fetch_retry_delay_ms: 500` | 瞬断窓を跨ぐための待機後に1回リトライ             |
| HTTP/2 (自動)               | 同一ホストへの接続を多重化し、新規TCP接続数を削減 |

### エラー切り分け表

| periodic_stats の指標                 | 疑うべき原因                                             |
| ------------------------------------- | -------------------------------------------------------- |
| `ferr_timeout` が多い                 | CGN瞬断。`retry_saved` で救済されていれば緩和は機能中    |
| `ferr_connect` + `NetworkUnreachable` | IPv6到達不能(コンテナにv6疎通がない場合)                 |
| `ferr_reset` が多い                   | 接続プール内の死んだ接続の再利用                         |
| `retry_saved / retry_attempts` が低い | 瞬断が長い(3秒超)。`connect_timeout_ms` の引き上げを検討 |
| `http2_responses` が0                 | HTTP/2ネゴシエーション失敗。TLS設定を確認                |

### 本番ログでの効果確認の観点

- `ferr_timeout` のうち `retry_saved` で救済された比率(目標: 瞬断起因の失敗の大半が救済)
- エラー率が大幅に低下すること(目標: 3%以下)
- 失敗時の所要時間が10秒張り付きから最大約7秒(3秒+0.5秒+残り)に短縮
- HTTP/2比率(`http2_responses / (http1_responses + http2_responses)`)と新規接続数の減少傾向
