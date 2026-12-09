# 改造版 herdr を入れて、エージェントの状態申告・ボード・質問シートを使う

herdr を使っていて、Claude Code・Codex・agy に「状態の申告」「ボード」「質問シート」を使わせたい人のための手順書。
自分で読みながら進めても、この文書をエージェントに渡して「この手順で設定して」と頼んでもよい。
手順の中の判断（どのエージェントを使うか、Homebrew で入れたか など）は、その人の環境に合わせて選ぶ。

## できるようになること

| 機能 | 見え方 | 何がうれしいか |
| --- | --- | --- |
| 状態の申告（`set_status`） | サイドバーの agents パネルが「確認待ち／実行中／監視中／完了」の見出しに分かれる | たくさんのエージェントを並べていても、自分の返事を待っているものと閉じてよいものが一目で分かる |
| ボード（`update_board`） | ペインの右の欄に「あなたへ（判断・作業のお願い）」「To-Do」「リンク」が出る。全エージェントの「あなたへ」はサイドバー下段にまとまる | スクロールで会話を遡らずに、頼まれていることと開き直したい URL が分かる |
| 質問シート | ボードの「質問シートで答える」からブラウザのページが開き、質問ごとに背景・選択肢・画像を読んで回答を送れる | 1行では答えられない質問に、会話を読み返さずに後から答えられる |
| 相談 | 質問シートの「相談」で、その質問についてエージェントと何往復でも話せる | 元の会話を分岐して話すので、元の会話の文脈を汚さない。回答を送ると分岐は消える |

どれも公式版の herdr には無く、[shirakawayohane/herdr](https://github.com/shirakawayohane/herdr) の `custom` ブランチで足した機能。改造の一覧は [README.md](README.md)。

## 仕組み（なぜこの設定が要るか）

- ボードと質問シートは herdr のサーバーが持つ。そのため herdr 本体を改造版に入れ替える
- エージェントは `herdr mcp` を MCP サーバーとしてつなぎ、`set_status` と `update_board` を呼ぶ。いつ・どう呼ぶかの説明は MCP の instructions として herdr から渡るので、CLAUDE.md や AGENTS.md に書き足す必要はない。agy だけは instructions をモデルに渡さないので、フックで注入する
- 質問シートの「相談」は、ペインのエージェントの会話 ID を使って会話を分岐する。会話 ID は herdr のエージェント連携（`herdr integration`）のフックが herdr に知らせる

## 前提

- macOS（Apple Silicon・Intel）か Linux（x86_64・aarch64）
- `curl` と `python3` がある
- 公式版を使っている場合、その版が 0.9.5 以下であること（`herdr --version`）。改造版は公式の v0.9.5 を起点にしている。版を下げる方向の入れ替えは試していないので、公式版のほうが新しいなら入れ替えずに相談する

## 1. 改造版を入れる

リリースの更新情報 `fork.json` から自分の環境のファイルを取り、`fork.json` に書かれた SHA-256 と照合してから `~/.local/bin/herdr` に置く。

```bash
case "$(uname -s)-$(uname -m)" in
  Darwin-arm64)  ASSET=macos-aarch64 ;;
  Darwin-x86_64) ASSET=macos-x86_64 ;;
  Linux-x86_64)  ASSET=linux-x86_64 ;;
  Linux-aarch64) ASSET=linux-aarch64 ;;
esac
mkdir -p ~/.local/bin
curl -fsSL -o /tmp/herdr-fork.json https://github.com/shirakawayohane/herdr/releases/latest/download/fork.json
URL=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["assets"][sys.argv[2]]["url"])' /tmp/herdr-fork.json "$ASSET")
SHA=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["assets"][sys.argv[2]]["sha256"])' /tmp/herdr-fork.json "$ASSET")
curl -fL -o ~/.local/bin/herdr.new "$URL"
python3 -c 'import hashlib,sys; sys.exit(0 if hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest()==sys.argv[2] else "sha256 mismatch")' ~/.local/bin/herdr.new "$SHA"
chmod 755 ~/.local/bin/herdr.new && mv -f ~/.local/bin/herdr.new ~/.local/bin/herdr
~/.local/bin/herdr --version    # 0.9.5-fork.<日時>-<コミット> と出る
```

次に、どのシェルからも改造版が起動するようにする。

- `which -a herdr` の先頭が `~/.local/bin/herdr` であること。違うなら `~/.local/bin` を PATH の前のほうに足す
- Homebrew で公式版を入れているなら `brew unlink herdr && brew pin herdr` する。PATH の順番しだいで公式版の画面（クライアント）が起動して改造が効かなくなり、`brew upgrade` で公式版がまたリンクされるため
- 改造版は公式版の更新を見に行かない。公式版の更新で改造が消えるのを防ぐため

## 2. 動いている herdr を入れ替える

herdr のサーバーが動いていなければ、`herdr` を起動するだけでよい。

動いているなら、ペインのプロセスを止めずに新しいバイナリへ引き継ぐ（live handoff）。herdr のペインの中から実行してもよい。

```bash
CURRENT_EXE="$(ps -ax -o pid=,args= | awk '$2 ~ /herdr$/ && $3 == "server" {print $2; exit}')"
NEW_VERSION="$(~/.local/bin/herdr --version | awk '{print $2}')"
env -u HERDR_ENV -u HERDR_PANE_ID -u HERDR_SOCKET_PATH -u HERDR_BIN_PATH \
  "$CURRENT_EXE" server live-handoff --import-exe ~/.local/bin/herdr --expected-version "$NEW_VERSION"
```

- 引き継ぎは、いま動いているサーバー（古いバイナリ）に頼む。そのため `CURRENT_EXE` で古いほうを呼ぶ
- `HERDR_*` を外すのは、herdr のペインの中から実行したときに、命令がペインの環境変数に従って別の宛先へ向くのを防ぐため
- 引き継ぐと画面（クライアント）は閉じるので、`herdr` を打ち直す。ctrl+click の判定などはクライアント側にもあるので、開き直すまで改造の一部が効かない
- 引き継ぎに失敗したら `herdr server stop` してから `herdr` を起動する。ペインの並びは戻るが、中のプロセスは止まる

## 3. エージェント連携を入れ直す

使うエージェントの分だけ実行する。改造版のバイナリで入れ直すと、フックが改造版に合った版になる。

```bash
herdr integration install claude
herdr integration install codex
herdr integration install antigravity-cli   # agy
herdr integration status                    # 使うものが current になっていること
```

## 4. エージェントに `herdr mcp` をつなぐ

どのエージェントでも、`herdr` は `~/.local/bin/herdr` の絶対パスで書く。エージェントの起動のされ方によっては PATH が違い、公式版や別の herdr が起動してしまうため。

### Claude Code

```bash
claude mcp add -s user herdr -- "$HOME/.local/bin/herdr" mcp
claude mcp get herdr    # Status: ✔ Connected
```

許可を確認しながら使っている場合は、`~/.claude/settings.json` の `permissions.allow` に次の2つを足す。毎ターンの終わりに `set_status` を呼ぶので、足さないと毎回許可を聞かれる。

```json
"mcp__herdr__set_status",
"mcp__herdr__update_board"
```

### Codex

`~/.codex/config.toml` に足す。TOML では `~` が展開されないので、`echo $HOME` の結果で書く。

```toml
[mcp_servers.herdr]
command = "/Users/<自分のユーザー名>/.local/bin/herdr"
args = ["mcp"]
```

**herdr の中では Codex を `--no-daemon` で起動する。** 0.174 以降の Codex は、`--no-daemon` を付けないと会話を裏の共有サーバーで動かす。フックと MCP もその共有サーバー側で動き、環境変数はそのサーバーを最初に起動したペインのものになる。その結果、ボードと状態の申告が別のペインに書かれる。毎回付けるのを忘れないよう、シェルで包む。

zsh・bash の例（`~/.zshrc` や `~/.bashrc` に書く）:

```sh
# herdr のペインの中だけ、codex の対話起動に --no-daemon を付ける
if [ "${HERDR_ENV:-}" = 1 ]; then
  codex() {
    case "${1:-}" in
      exec|e|review|login|logout|mcp|plugin|app-server|remote-control|app|completion|update|doctor|sandbox|debug|apply|queue|archive|delete|unarchive|cloud|exec-server|features|agents|help|--help|-h|--version|-V|--remote|--remote=*|--no-daemon)
        command codex "$@" ;;
      *)
        command codex --no-daemon "$@" ;;
    esac
  }
fi
```

fish の例（`~/.config/fish/conf.d/herdr-codex.fish`）:

```fish
if test "$HERDR_ENV" = 1
    function codex --description 'Codex without the shared server inside herdr'
        switch "$argv[1]"
            case exec e review login logout mcp plugin app-server remote-control app completion update doctor sandbox debug apply queue archive delete unarchive cloud exec-server features agents help --help -h --version -V --remote '--remote=*' --no-daemon
                command codex $argv
            case '*'
                command codex --no-daemon $argv
        end
    end
end
```

サブコマンド（`exec` など）には付けない。対話の画面を開くとき（`codex`、`codex --yolo`、`codex resume <ID>` など）だけに付ける。

Codex で `set_status` や `update_board` を呼ぶたびに承認を求められる場合は、Codex の承認の設定でこの2つを許可する。

### agy（Antigravity CLI）

1. `~/.gemini/config/mcp_config.json` の `mcpServers` に足す（パスは絶対パスで書く）

   ```json
   "herdr": {
     "command": "/Users/<自分のユーザー名>/.local/bin/herdr",
     "args": ["mcp"]
   }
   ```

2. `~/.gemini/antigravity-cli/settings.json` の `permissions.allow` に足す

   ```json
   "mcp(herdr/set_status)",
   "mcp(herdr/update_board)"
   ```

3. agy は MCP サーバーの instructions をモデルに渡さない。そのままでは、いつ `set_status` を呼ぶか、ボードに何を書くかが伝わらない。会話の開始時に herdr から説明を取ってきて注入するフックを置く。説明の文面は herdr 側にあるので、herdr を更新すればフックはそのままで新しい説明になる

   `~/.gemini/config/hooks/herdr-instructions.py`:

   ```python
   #!/usr/bin/env python3
   """agy の SessionStart フック: herdr mcp の instructions をシステムメッセージとして渡す。"""
   import json
   import os
   import subprocess
   import sys

   HERDR = os.path.expanduser("~/.local/bin/herdr")


   def emit(obj):
       print(json.dumps(obj, ensure_ascii=False))
       sys.exit(0)


   try:
       sys.stdin.read()
   except Exception:
       pass

   # herdr のペインの外で起動した agy には何もしない
   if os.environ.get("HERDR_ENV") != "1" or not os.environ.get("HERDR_PANE_ID"):
       emit({})

   init = {"jsonrpc": "2.0", "id": 1, "method": "initialize",
           "params": {"protocolVersion": "2025-03-26", "capabilities": {},
                      "clientInfo": {"name": "agy-herdr-instructions", "version": "1"}}}
   try:
       proc = subprocess.Popen([HERDR, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, text=True)
       proc.stdin.write(json.dumps(init) + "\n")
       proc.stdin.flush()
       line = proc.stdout.readline()
       proc.kill()
       instructions = json.loads(line)["result"].get("instructions") or ""
   except Exception:
       emit({})

   if not instructions:
       emit({})

   text = ("Instructions from the herdr MCP server (its tools are set_status and update_board):\n\n"
           + instructions)
   emit({"injectSteps": [{"systemMessage": {"systemMessage": text}}]})
   ```

   `~/.gemini/config/hooks.json` の一番外側のオブジェクトに足す（`herdr integration install antigravity-cli` が書いた `"herdr"` の項目は残す）:

   ```json
   "herdr-instructions": {
     "SessionStart": [
       {
         "type": "command",
         "command": "python3 ~/.gemini/config/hooks/herdr-instructions.py",
         "timeout": 10
       }
     ]
   }
   ```

## 5. 確かめる

設定を変える前から動いていたエージェントには MCP がつながっていないので、新しく起動したエージェントで確かめる。

1. herdr のペインでエージェントを起動し、何か1つ頼む。返事が終わると、agents パネルの見出し（確認待ち・完了など）の下にそのエージェントが入る。見出しが出ないときは、パネル上部の右端にある並び替えの表示をクリックして「status」に切り替える
2. 「判断が必要な質問を、背景つきで1つボードに載せて」と頼む。ペインの右の欄に「あなたへ」と「質問シートで答える」が出る
3. 「質問シートで答える」をクリックするとブラウザでシートが開く。回答を書いて「回答を送信」すると、エージェントに次の入力として届く
4. シートの質問カードの「相談」を押すと右にチャットが開く。最初の返事は会話の分岐を作るので数秒〜数十秒かかる

うまくいかないとき:

- エージェントの返事に `not shown in any Herdr pane` と出る: herdr のペインの外で動いているか、Codex を `--no-daemon` なしで起動している
- 「相談」が使えない: ペインのエージェントの会話 ID を herdr が知らない。`herdr integration status` を見て、そのエージェントの連携が current か確かめる。「相談」は `claude`・`codex`・`agy` を PATH か標準の場所（`~/.local/bin`、Codex は `/opt/homebrew/bin` か `/usr/local/bin` も）から探して起動する

## 使い方の要点

- エージェントが申告し忘れると、その行は前の見出しに残る。agents パネルの行を右クリックすると、確認待ち・監視中・完了へ手で移せる
- ボードの欄は、エージェントがいるときはペインの右に常に幅34で確保される（出たり消えたりでペイン幅が変わり、Claude Code の表示が崩れたため）。ペインの幅が60列を切ると出ない
- 質問シートのページは `127.0.0.1` だけで待ち受ける。ssh 先で動かしている herdr のシートは、手元のブラウザからはそのままでは開けない
- シートの書きかけはブラウザに保存されるので、閉じても消えない

## 更新

改造版の herdr は、動いている間30分ごとに最新リリースを確認し、新しい版があれば通知する。次で入れ替わる（ペインのプロセスは止まらない）。

```bash
herdr update --handoff
```

その後 `herdr` を打ち直す。

macOS では、デスクトップ・ダウンロードなどへのアクセス許可をバイナリの署名で覚える。キーチェーンに Apple Development か Developer ID の証明書があれば、`herdr update` が毎回同じ名前で署名し直すので許可が引き継がれる。証明書が無ければ、更新のたびに許可を聞き直される。

## 公式版へ戻す

```bash
rm ~/.local/bin/herdr
brew unpin herdr && brew link herdr    # Homebrew で入れていた場合
herdr server stop
herdr
```

版を下げる方向の live handoff は試していないので、サーバーを止めてから起動し直す。
