# pr-wake

GitHubのPRの変化を知らせるmacOS用ツール。

- `watch`: PRのレビュー指摘やCIの失敗をAIワーカーへ伝える
- `review`: 自分へのレビュー依頼を通知し、AIによるレビューを始める

それぞれ別に常駐し、片方だけでも使える。

## インストール

Rustと`gh`を用意し、`gh`でGitHubにログインする。

```bash
scripts/install.sh
```

実行ファイルは`~/.local/bin`に入る。

## watch

ワーカーのPRにレビュー指摘、競合、必須チェックの失敗があったとき、担当チャットへ知らせる。
Codex AppとT3 Codeに対応する。

```mermaid
sequenceDiagram
  participant W as タスクワーカー（Codex）
  participant G as GitHub
  participant P as pr-wake watch
  participant H as harnexus
  W->>P: watch linkでPRを紐づける
  W->>G: PRを出す
  G-->>P: レビューコメント・競合・チェック失敗
  P->>H: 公開call socketで送信を頼む
  H->>W: チャットへメッセージを送る
  W->>G: 対応してpush
```

### 導入

1. [harnexus](https://github.com/riii111/harnexus)のcall socketを有効にして起動する
2. `~/.config/harnexus/pr-watch.json`に監視するリポジトリとGitHubアカウントを書く
3. `pr-wake watch install`で常駐を始める
4. Codex Appへ送る場合は、送信元に使うチャットで`pr-wake watch sender`を実行する

設定例:

```json
{
  "repositories": {
    "owner/repo": { "account": "github-user" },
    "another-owner/*": { "account": "github-user" }
  }
}
```

ワーカーのチャットで`pr-wake watch link <PRのURL>`を実行すると、そのPRの監視が始まる。
`owner/*`は、そのownerのすべてのリポジトリに適用する。同じリポジトリの個別設定があればそちらを優先する。
ワイルドカード指定で引数なしの`dry-run`を使うと、そのownerで紐づけ済みのPRを確認する。
T3 Codeのスレッドへは`t3` CLIで送るため、送信元の登録は要らない。

監視状況は`pr-wake watch status`で確認できる。

### レビューBotを追加・削除する

監視するレビューBotを変えるときは、`pr-watch.json`と同じディレクトリに`review-bots.json`を置く。
通常の保存先は`~/.config/harnexus/review-bots.json`。
[設定例](review-bots.example.json)をコピーし、使うBotだけを配列に残す。変更は次の監視周期から反映される。

```json
[
  "coderabbit",
  "claude",
  { "id": "example", "name": "Example Review", "login": "example-reviewer[bot]" }
]
```

CodeRabbitとClaudeは名前だけで指定できる。ほかのBotを追加するときは末尾の例を複製して、次の3項目を書き換える。

| 項目 | 指定する値 |
|---|---|
| `id` | 監視履歴に使う固有のID。英小文字・数字・ハイフンを使い、同じBotでは変えない |
| `name` | 通知に表示する名前 |
| `login` | GitHubのコメント投稿者のログイン名。`[bot]`も含めて指定する |

このファイルがあると、`pr-watch.json`の`reviewBots`に代わって配列全体を使う。移行後は`reviewBots`を省略できる。
両方に設定を残す場合は、どちらも検証される。既定のBot名の誤記や`id`・`login`の重複があると、修正するまで監視が止まる。
ファイルがなければ従来の`reviewBots`を使い、そちらも省略するとCodeRabbitだけを使う。

`[]`にするとBot専用の判定を無効にする。リストから外したBotのコメントは通常のコメントとして扱う。
投稿自体を無視するときは、`pr-watch.json`の`ignore`に`{"author": "example-reviewer[bot]"}`を追加する。

### マージの通知

既にワーカーと紐づいたPRのマージを、別の統括チャットへ知らせる。
通知はGitHubの状態を再確認する契機として使い、通知だけで後続作業の完了を判断しない。

初回は[harnexusのObserver inbox](https://github.com/riii111/harnexus/blob/main/docs/thread-autonomy.md#observer-inbox)を有効にし、`harnexus observer register pr-wake`で登録する。
統括チャットの自律実行を開始するたびに、その世代で`observer:pr-wake`をbindする。
新しいpr-wakeを導入した後はwatchを再起動する。

統括チャットで、対象と現在の世代を指定する。

```sh
pr-wake watch merge-watch <PRのURL> --generation <世代>
pr-wake watch merge-status
pr-wake watch merge-unwatch <PRのURL> --generation <世代>
```

GitHubでマージ済みと確認した場合だけ通知する。単にクローズされたPRは対象外。
登録はワーカーへの既存の配送先を変更しない。
`merge-status`の`waiting`は監視中、`sent`は通知の受付、`rejected`は世代や登録などによる拒否を示す。
`sending`が残る場合は送達を確認できないため再送しない。
解除後に同じ世代で再登録した場合も、送達が不明または受付済みの通知は再送しない。
確実に送信されなかった場合は同じ通知を次回再試行する。
通知の欠落や旧版のwatchが動いている場合に備え、統括チャットでも定期的にGitHubを照合する。

### Codex Cloudのworker

Macの常駐監視は、タスクの統括が登録したCloud workerのチャットだけを1分間隔で確認する。
監視対象のリポジトリにPRを作成すると、そのworkerにPRを紐づける。
監視中のPRは元の担当を維持する。読み取りが途中で失敗した場合は、次回、最後に確認を終えたターンから再確認する。
Cloudの通知にも、Macで登録した送信用チャットを使う。

## review

自分宛てのレビュー依頼を通知し、選んだSkillでAIのレビューを始められる。

```mermaid
sequenceDiagram
  participant G as GitHub
  participant P as pr-wake review
  actor U as 自分
  participant C as Codex App
  G-->>P: 自分宛てのレビュー依頼
  P->>U: 通知（依頼者・PRタイトル・変更の規模）
  U->>P: 通知のメニューからSkillを選ぶ
  P->>C: review-homeにスレッドを作り、PRのheadのworktreeでレビューを始める
  C-->>U: レビュー結果
  U->>G: 確認して投稿
```

### 導入

1. `brew install vjeantet/tap/alerter`でalerterを入れる
2. 空のフォルダ`~/review-home`を作り、Codex Appのプロジェクトとして追加する
3. `config.example.json`を`~/.config/pr-wake/review.json`にコピーし、リポジトリとSkillの選択肢を書く
4. `pr-wake review install`で常駐を始め、初回の通知でmacOSの通知を許可する

設定例の`batches`では、平日の10:50と15:50（Macの時刻）に、ためた依頼のレビューを始めるか報告だけにするかを決めて開始し、11:00と16:00にまとめて報告する。
紐づけたPRの再依頼では、前回のSkillが使えるときはそれを使い、それ以外は`choices`の先頭のSkillを使う。
また、初回起動時に記録した既存依頼を除き、依頼の状態が直近30日以内に更新されたPRの未読のGitHub通知は、メンションを除いて購読を解除し、完了にする。クローンを設定していないリポジトリも対象になる。
依頼ごとに通知でSkillを選ぶには、設定から`batches`を削除する。

通知を押すと、PRをブラウザで開いてから同じ通知をもう一度出す。
既定のブラウザがChromeなどChromium系なら、新しいウィンドウで開く。

選んだレビューは、harnexusでCodex Appの`review-home`のプロジェクトにスレッドを作って始める。
pr-wakeは`repositories`に書いたクローンからPRのheadのworktreeを作り、その場所をプロンプトに足す。
スレッドを作るには次を用意する。

- harnexusのcall socketを有効にする
- `pr-wake watch sender`で送信元のチャットを登録する

用意がないなどでスレッドを作れないときは、同じプロンプトでスレッドを開き、Enterで始める。
pr-wakeのworktreeは自動で消えないため、不要になったら`git worktree remove`で削除する。

`pr-wake review smoke --pr owner/repo#123`で通知からレビューを始めるまでを試せる。

### 再レビュー

pr-wakeが作ったスレッドは、作った時点でPRへ紐づける。
それ以外のスレッドは、そのスレッドで`pr-wake review link <PRのURL>`を実行すると紐づく。
実行はレビュー用のSkillの手順に含める。
`~/.config/pr-wake/review.json`がない環境では紐づけず、エラーで終わる。
自分が作成したPRは紐づけず、`skipped`で始まる行を出して正常に終わる。紐づけたときは`linked`で始まる。

紐づけたPRに再依頼が届くと、通知でSkillを選ばなくても、新しいスレッドを開かず、前回のレビューと同じSkillで、その時点のheadのレビュー依頼をそのスレッドへ送る。
送れたことは通知で知らせる。
前回のレビューの記録がないPRは、通常どおり通知でSkillを選ぶ。

送信にはharnexusのcall socketと、`pr-wake watch sender`で登録した送信元のチャットを使う。
送れなかったときや送れたか分からないときは、前回の文脈と分かれないよう、新しいスレッドを開かずに失敗として通知する。

### まとめてレビューする

設定に`batches`を書くと、依頼が届いても通知せずにためておき、決まった時刻にまとめてレビューを始める。
書かなければ、依頼ごとに通知してSkillを選ぶ。

```json
"batches": {"readyAt": ["11:00", "16:00"], "leadMinutes": 10}
```

- `readyAt`: レビューの結果を読む時刻。Macのタイムゾーンで`HH:MM`と書く
- `leadMinutes`: `readyAt`の何分前にレビューを始めるか。省略すると10分

月〜金の各`readyAt`の`leadMinutes`前に、ためた依頼のレビューを始める。
`readyAt`に、`review-home`へ「レビュー報告」のスレッドを1回作る。
報告のスレッドは各レビューのスレッドを読み、PRごとに判定と要点、PRとレビューのスレッドへのリンクを並べる。
Enterで送るまで始まらないPR、報告だけにしたPR、始められなかった依頼の件数も載せる。
報告のスレッドを作れないときは、代わりに「レビュー N件」の通知を出す。
始められなかった依頼は、従来どおり依頼ごとの失敗の通知も出す。
スリープなどで開始時刻を過ぎたときは、同じ日のうちに気づいた時点で1回だけ始める。
`readyAt`も過ぎていれば、報告は始め終えたときに出す。
`readyAt`の前に常駐が止まっても、報告は再開後の`readyAt`か、過ぎていれば再開した時点で1回だけ出す。

始めるか報告だけにするかは、始める時点のレビュアーの人数で決める。
人数は、自分と、指名されている人と、レビューを送った人を数える。
PRの作成者とbotは数えない。

- 自分だけ: レビューを始める
- 2人: レビューを始める。ただし他の人が承認済みなら報告だけにする
- 3人以上: 報告だけにする

レビュアーを読めなかった依頼は、取りこぼさないようレビューを始める。
Skillは、紐づけたPRの再依頼で前回の選択肢を使えるときはそれを使い、それ以外は`choices`の先頭を使う。
紐づけたPRの再依頼も同じくためて、時刻になったらそのスレッドへ送る。

`pr-wake review now`で、ためた依頼を同じ基準でその場で始め、始め終えたら報告する。
`pr-wake review now --pr <PRのURL>`は、そのPRだけを人数に関係なく始める。
対象は、ためている依頼か報告だけにした依頼があるPRに限る。
どちらも常駐中のreviewに依頼を渡すだけなので、結果は報告のスレッドと`pr-wake review logs`で確認する。

`pr-wake review status`では、ためている依頼を`queued`、報告だけにした依頼を`reported`と表示する。

#### ためた依頼から選んで始める

`pr-wake review list`で、ためている依頼の一覧を表示する。
PRとレビューチャットのURLをコピーするときは `pr-wake review list --plain` を使う。
Codex Appの会話で`$pr-wake-review-queue`を使うと、PRごとの変更の要約つきで一覧を示し、選んだ依頼のレビューを始めて、開始したチャットのリンクを返す。
選んだ依頼も、決まった時刻と同じ人数の基準で、始めるか報告だけにするかを決める。
起動結果はSkillを使った会話へまとめて返す。
一覧を出した後に取り下げられた依頼や、すでに始めた依頼は始めない。

このSkillはリポジトリの`.agents/skills`にある。
ほかのプロジェクトの会話でも使うには、`~/.codex/skills`へリンクを張る。

```bash
ln -s "$PWD/.agents/skills/pr-wake-review-queue" ~/.codex/skills/
```

#### GitHubの通知

`batches`を書くと、受け付けたPRのGitHub通知を整理する。
初回起動時に記録した既存依頼を除き、依頼の状態が直近30日以内に更新されたPRの未読の通知は、スレッドの購読を解除して完了（Done）にする。
自分がレビューを送ると購読が戻るため、その後の通知も同じように整理する。
メンション（reasonが`mention`・`team_mention`）の通知は残す。
整理に失敗してもログに残すだけで、レビューの流れは止めない。

コマンドの一覧は`pr-wake watch --help`と`pr-wake review --help`で確認できる。
