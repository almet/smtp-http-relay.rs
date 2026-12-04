# smtp-http-relay

Send emails from your browser, using an easy to host and easy to use HTTP
relay/proxy, which accepts CORS headers.

This is a barebones binary to run as a service, which will proxy things for
you. It doesn't need any configuration, except chosing the port and adding
SSL/TLS on top.

## Run

```sh
./smtp-http-relay                 # listens on 127.0.0.1:8025
# Or specify the port with
./smtp-http-relay --bind 0.0.0.0:9000
PORT=9000 ./smtp-http-relay
```

The SMTP server and credentials travel with each request.

## Send an email

To send an email, `POST /send` with this JSON body:

```json
{
  "smtp": { "host": "smtp.anonymous.ninja", "username": "tipper@anonymous.ninja", "password": "…", "encryption": "starttls" },
  "from": "tipper@anonymous.ninja",
  "to": ["April O'Neil <april.oneil@channel6.press>"],
  "subject": "Documents",
  "text": "You will want to see these.",
  "html": "<p>You will want to see these.</p>",
  "attachments": [
    { "filename": "documents.pdf", "content_type": "application/pdf", "content_base64": "JVBERi0…" }
  ]
}
```

`smtp.encryption` is `tls` (default, port 465), `starttls` (port 587) or `none` (port 25);
`smtp.port` overrides the port. `username` and `password` are optional. Optional fields:
`html`, `reply_to`, `cc`, `bcc`, `attachments`. Requests are limited to 25 MiB.

Replies: `{"ok": true}`, or `{"ok": false, "error": "…"}` with status 400 (bad request),
422 (malformed JSON) or 502 (the SMTP server refused).

From a web page:

```js
await fetch("https://relay.anonymous.ninja/send", {
  method: "POST",
  headers: { "Content-Type": "application/json" },
  body: JSON.stringify({
    smtp: { host: "smtp.anonymous.ninja", username: "tipper@anonymous.ninja", password: "…", encryption: "starttls" },
    from: "tipper@anonymous.ninja",
    to: ["april.oneil@channel6.press"],
    subject: "Documents",
    text: "…",
  }),
});
```

`GET /health` answers `ok`.
