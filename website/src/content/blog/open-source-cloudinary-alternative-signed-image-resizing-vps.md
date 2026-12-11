---
title: "The Open Source Cloudinary Alternative for Public Image Resizing on a VPS"
seoTitle: "Open Source Cloudinary Alternative for VPS Images"
date: "2026-05-13T04:39"
description: "Compare Cloudinary-style image transforms with Tako's self-hosted public image URLs, WebP/AVIF output, and source allowlists."
image: 0e292c22eac5
---

Cloudinary is great because it made image infrastructure feel like a URL.

Upload an original, ask for the shape you need, and the image pipeline takes care of resize, crop, format, delivery, and cache behavior. [ImageKit](https://imagekit.io/docs/image-transformation) has the same general appeal: put transformation intent in the delivery path, keep your app code small, and stop writing one-off resize handlers for every avatar, gallery, and product card.

That is the right shape. The question is where it should live.

For a lot of apps, a full hosted media platform is the right answer. If media is its own product surface, use the thing built for that. Tako is not trying to become that. Tako's image service is smaller on purpose: public image resizing, safe source fetching, WebP/AVIF output, and cache policy inside the same self-hosted platform that already runs your app on a VPS.

## The Difference Is Ownership

Cloudinary and ImageKit are media platforms. You integrate your app with their delivery layer, and their URL format becomes the public contract for media. Cloudinary documents [delivery URL signatures](https://cloudinary.com/documentation/delivery_url_signatures) for protecting transformed delivery URLs. ImageKit documents [basic media delivery security](https://imagekit.io/docs/media-delivery-basic-security) and URL-based transformation parameters. Both are mature, useful systems.

Tako starts from a different assumption: the image is part of the app.

Your app calls `imageUrl()` from `tako.sh`, gets back a path under its own route, and sends that to the browser:

```ts
import { imageUrl } from "tako.sh";

const avatar = imageUrl(`/avatars/${user.id}.jpg`, { width: 640 });
```

The URL uses Tako's reserved public optimizer endpoint:

```txt
/_tako/image?src=%2Favatars%2Fuser-123.jpg&w=640
```

The URL carries no signature or image secret. The proxy checks the source and transformation against the app's allowlists before fetching or decoding the image. Every source used here must be suitable for public access. Private objects use direct signed download URLs; private image transformations are not supported.

Hosted media platforms make image delivery an external platform contract. Tako makes it an app-owned contract enforced by the proxy that already handles routing, TLS, channels, static assets, and deploys. The broader routing model is documented in [How Tako Works](/docs/how-tako-works/), and the deploy surface is in [Deployment](/docs/deployment/).

| Concern              | Cloudinary / ImageKit style                     | Tako style                                     |
| -------------------- | ----------------------------------------------- | ---------------------------------------------- |
| Where transforms run | Hosted media platform                           | Your `tako-server`                             |
| URL host             | Media service domain or configured media host   | Your app route                                 |
| Source control       | Media platform integration policy               | App-configured source and transform allowlists |
| Storage model        | Platform-managed or configured origin storage   | Public local paths or allowed remote sources   |
| Best fit             | Full media pipeline and global delivery product | App-owned images on self-hosted apps           |

None of that makes one side universally better. It just changes the tradeoff. If images are one infrastructure need inside a self-hosted app, Tako keeps the moving parts close to the app that knows the policy.

## Bound The Transformation Surface

The proxy limits which sources and output variants a public URL can request. Configure those limits in `tako.toml`:

```toml
[images]
local_patterns = ["/avatars/**", "/assets/**"]
remote_patterns = ["https://cdn.example.com/images/**"]
sizes = [320, 640, 960, 1200, 1920]
qualities = [75]
formats = ["webp", "avif"]
```

Remote sources are denied unless allowed by `remote_patterns`. Local sources default to `["/**"]`. Defaults allow the five widths above, quality `75`, and WebP. Each configured array replaces its default. The JavaScript helpers accept those five widths; requesting another quality or format requires the app to allow it.

```ts
const hero = imageUrl("/assets/home-hero.jpg", { width: 1200 });
```

For responsive images, `imageSrcSet()` returns `src`, `srcSet`, and `sizes`. Source and transform limits apply to every generated variant. See [Images](/docs/images/) for configuration, storage integration, and cache behavior.

```d2
direction: right

app: "Your app server" {
  style.fill: "#FFF9F4"
  style.stroke: "#2F2A44"
}
browser: Browser {
  style.fill: "#9BC4B6"
}
proxy: "tako-server\n/_tako/image" {
  style.fill: "#E88783"
}
source: "App image source\npublic/ or backend" {
  style.fill: "#FFF9F4"
  style.stroke: "#2F2A44"
}
codecs: "Image codecs\nWebP / AVIF" {
  style.fill: "#9BC4B6"
}

app -> browser: "return public image URL"
browser -> proxy: "GET image path"
proxy -> proxy: "check source and transform allowlists"
proxy -> source: "fetch original safely"
source -> codecs: "decode and transform"
codecs -> browser: "optimized bytes + cache headers"
```

## The Security Boundary Is The App Boundary

The quiet feature in Tako Images is not AVIF. It is where the security decision happens.

Your app configures which public sources and output variants the optimizer may serve. The proxy enforces those limits before fetching source bytes. A public optimizer URL does not grant access to private images.

Remote sources are allowed, but not casually. Tako rejects unsupported schemes, userinfo, fragments, recursive image optimizer URLs, private and local hosts, private and local IPs, and private or local DNS results. Redirects are not followed for remote image fetches. Source byte limits and decoded image limits protect the transform path. Failed optimizer responses use `Cache-Control: private, no-store`.

That matters for self-hosted apps because the image optimizer sits next to your app. If a VPS app accepts an arbitrary remote image URL and then fetches it from the server side, it needs SSRF guardrails. Tako bakes those guardrails into the platform.

The same pattern shows up elsewhere in Tako. Secrets are delivered through the runtime bootstrap, durable channels live under reserved `/_tako/*` routes, and workflows talk to the server over an internal socket. The app declares intent; the platform enforces the dangerous edges. The SDK shape is covered in the [framework guides](/docs/framework-guides/), and the config surface lives in [`tako.toml`](/docs/tako-toml/).

## When To Use Which

| You need                                                                                                           | Pick                   |
| ------------------------------------------------------------------------------------------------------------------ | ---------------------- |
| Digital asset management, upload workflows, video, rich transformation catalogs, and global managed media delivery | Cloudinary or ImageKit |
| A simple hosted image CDN for a team that does not want to operate media transforms                                | Cloudinary or ImageKit |
| Public thumbnails, avatars, product photos, and local app assets on a self-hosted VPS app                          | Tako                   |
| One deploy surface for app code, routing, TLS, secrets, workflows, channels, static files, and image resizing      | Tako                   |

Tako is the open-source Cloudinary alternative only in the slice that many app developers need first: public image resizing on the server they already own. It is trying to make the common case boring enough that you do not need to bolt on another service just to crop an avatar.

That is the broader Tako bet. A deployment platform should not stop at "your process is running." Real apps need HTTPS, routes, secrets, logs, workflows, channels, and images. You can assemble those from separate services, and sometimes you should. But when the primitive belongs to the app, Tako tries to keep it inside the same app-shaped boundary.

Read the full image behavior in [How Tako Works](/docs/how-tako-works/), deploy it through the normal [`tako deploy`](/docs/cli/) flow, or browse the implementation in the [Tako repo](https://github.com/tako-sh/tako). The nice part is that there is no second platform to introduce. If your app runs on Tako, public image resizing is already in the box.
