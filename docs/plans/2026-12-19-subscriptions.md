# Subscriptions on `ikam watch`, so a reader such as Claude can read the alerts (E960 to E962)

Status: E960 measured, E961 built off by default (branch claude/project-thread-lyp94z, over the one-node branch), E962 planned.

## Why

The owner's nodes send alerts as phone pushes through ntfy.sh (a `command` channel running curl). He asked for "a better way for notifications so that you can read them directly", "Like ikam itself or chaotica could support subscriptions". Earlier rules that apply: "notifications should be data rather than in code. The interface itself can be in code" (Dec 7, E921), behaviour as config options (Nov 28), and E790's model, in which a message is graph data and delivery to a screen or a phone is one projection of it.

Two things stop a reader today. The nodes live on a private network that cloud sessions cannot reach. And a notice exists only in the watcher's memory until a channel takes it: one that a sink refuses waits in a memory outbox, and a restart loses it.

## E960: where can a cloud session read alerts? (measured from a cloud session, Dec 19)

| sink | reachable from a cloud session | who else can read | kept | what the owner sets up |
|---|---|---|---|---|
| ntfy.sh topic, its JSON poll API | no: the session's network refuses ntfy.sh (HTTP 403 at its proxy) | anyone who knows the topic name | 12 h by ntfy's default cache | nothing new |
| ntfy.sh e-mail forwarding (`X-Email`) | yes, as mail | the mailbox owner, and ntfy.sh | as long as the mailbox | an ntfy.sh account with a verified address, its token on each node; ntfy's default visitor limit is 16 mails at once, then 1 an hour, 24 a day |
| mail into his own mailbox over SMTP | yes: the mail connector searched and read his mailbox from this session | the mailbox owner | as long as the mailbox | a mail sign-in for the nodes (an app password) in each node's secrets file |
| issues in a private GitHub repository | yes, through the GitHub API | the repository's collaborators | until closed | a new private repository, a token on each node; not every session has GitHub |
| a file or the watcher's store on the Mac | no: cloud sessions cannot reach the private network; a session on the Mac can | the Mac's user | until removed | nothing new |
| a cloud database through a connector | yes | the account | as long as kept | a new account and a token on each node; the connector found here says it is deprecated |

So the reader's side is mail: every Claude session in this project (the chat, its morning brief and its check-ins) reads the mailbox through the connector, and the mailbox already decides who can read it. The node's side should not know about mail at all: it keeps the alerts as data and lets any number of readers subscribe, with mail as one sink.

## E961: the feed and its subscriptions

```yaml
spec:
  watch:
    notify:
      phone:                      # as today
        kind: command
        run: [/path/to/push.sh]
      mail:                       # a sink; send-mail.sh reads its server and sign-in from the environment
        kind: command
        run: [/path/to/send-mail.sh]
    subscribe:
      claude:
        via: mail
        every: 3600               # one digest an hour at most; the first notice goes at once
        idle_every: 86400         # and one a day even when nothing happened
        states: [firing, recovered]
```

- **Feed.** With a subscription set, each notice is also an item `w/feed/<n>` on the watcher's own record, written in that tick's commit, numbered from 1. Without one, nothing new is written.
- **Subscription.** A reader of the feed with its own cursor `w/sub/<name>`. It takes the items after its cursor that match `checks` and `states`, and sends them as one digest through the channel named in `via`, at most each `every` seconds. The cursor moves only when the sink took the digest, so a sink that is down, or a watcher that stops, delays a digest and never drops it. A channel a subscription names gets only digests, unless a check names it.
- **Digest.** Lines from the channel's own templates, the checks open now, and one JSON document between `--- ikam watch digest ---` and `--- end ---`: `{"ikam":"watch-digest/1", "watch", "subscription", "sent_at", "from", "to", "notices": [...], "open": [...]}`. `from` and `to` are the feed numbers it covers, so each digest starts where the last ended, and a reader sees a missing digest as a gap. `title.digest` and `text.digest` are templates; the channel's `detail: false` leaves details out.
- **Readers.** `experiments/watch/digest_read.py` reads digests out of mails or JSON lines: notices in order with repeats dropped, gaps, and what the newest digest says is open. A session on the Mac can subscribe a `file` channel and read the same JSON lines.

## E962 (planned): the same subscriptions as E790 messages

E961 keeps the feed inside one watcher. The next step is E790's message model: notices from every watcher and from the node itself as messages in a project's message store (E792), a subscription as a principal that `follows` a kind or a conversation (E798) with its cursor as the inbox net's state, and `ikam host` (what chaotica serves) answering `GET /api/msg/feed?since=N` for readers on the same network. Planned only; it waits on E792 and E793.

## Turning it on (the owner's steps, nothing done yet)

1. Choose the sender: an app password for his own mail account (the nodes mail him from himself), or an ntfy.sh account with e-mail forwarding.
2. Put `SMTP_URL`, `SMTP_USER`, `SMTP_PASS`, `MAIL_FROM` and `MAIL_TO` in each node's owner-only secrets file (`workload.env_file`, E946), for the workloads that run watchers.
3. Install this build on both nodes, add the `mail` channel and the `subscribe` group to each watcher's spec, and apply.
4. Optionally, a mail filter that labels `[ikam]` mail and skips the inbox.
