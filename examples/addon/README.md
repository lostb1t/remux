# Example addon

A small addon to test Remux with, and to start your own from. It needs Node 20 or newer and
nothing else. [docs/addon-spec.md](../../docs/addon-spec.md) explains everything it uses.

```sh
node server.mjs
```

1. Copy the address it prints, and add it in the dashboard: **Addons → New Addon → Stremio addon**.
   If Remux runs in Docker, replace `localhost` with an address that Remux can reach.
2. Click **Edit** on the addon and switch on **Playback**, **Watched & watchlist** and
   **Custom endpoints**. They are off when an addon is new.
3. Try an endpoint, with a key from the **API Keys** page:

```sh
curl "http://localhost:3000/remux/addons/org.remux.example/whoami?api_key=YOUR_KEY"
```

| Endpoint | Shows |
|---|---|
| `GET /hello` | An endpoint for everyone |
| `GET /echo`, `POST /echo` | How a request arrives at the addon |
| `GET /whoami` | A check for a sign-in, and calling Remux as the user |
| `GET /events` | What the addon heard about what users watch |
| `GET /page`, `GET /go` | A page, and a redirect to it |

Play something or mark it as watched, and the addon prints what Remux tells it. It also has a
stream for Big Buck Bunny (`tt1254207`).

| Variable | Default | |
|---|---|---|
| `PORT` | `7000` | |
| `SECRET` | A new one each time | Part of the address. Set it to keep the same address |
| `REMUX_URL` | `http://localhost:3000` | Where the addon can reach Remux |
