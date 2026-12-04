# smtp-http-relay

Send emails from your browser, using an easy to host and easy to use HTTP
relay/proxy, which accepts CORS headers.

This is a barebones binary to run as a service, which will proxy things for
you. It doesn't need any configuration, except chosing the port and adding
SSL/TLS on top.

## Run

```sh
# listens on 127.0.0.1:8025 by default
./smtp-http-relay

# Or specify the port with
PORT=9000 ./smtp-http-relay
```

The SMTP server and credentials travel with each request.

## Send an email

To send an email, `POST /send` with this JSON body:

```json
{
  "smtp": {
    "host": "smtp.anonymous.ninja",
    "username": "tipper@anonymous.ninja",                                                                                                 "password": "…",
    "encryption": "starttls"
  },
  "from": "tipper@anonymous.ninja",
  "to": [
    "April O'Neil <april.oneil@channel6.press>"
  ],
  "subject": "Documents",
  "text": "You will want to see these.",
  "html": "<p>You will want to see these.</p>",
  "attachments": [
    {
      "filename": "documents.pdf",
      "content_type": "application/pdf",
      "content_base64": "JVBERi0…"
    }
  ]
}
```

From a web page:

```js
await fetch("https://relay.anonymous.ninja/send", {
  method: "POST",
  headers: {"Content-Type": "application/json"},
  body: JSON.stringify({
    smtp: {
        host: "smtp.anonymous.ninja",
        username: "tipper@anonymous.ninja",
        password: "…",
        encryption: "starttls" },
    from: "tipper@anonymous.ninja",
    to: ["april.oneil@channel6.press"],
    subject: "Documents",
    text: "Hey, here are the docs!",
  }),
});
```

`GET /health` should answer `ok` at all times.
