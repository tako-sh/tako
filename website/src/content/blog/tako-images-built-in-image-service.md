---
title: "Tako Images: Built-In Image Service for Self-Hosted Apps"
date: "2026-05-11T11:31"
description: "Serve responsive public images with Tako. Generate image URLs, allow selected CDN sources, and cache resized WebP and AVIF variants on your server."
image: 653527a88f78
---

A shop needs the same product photo in a small search result, a wide gallery, and a full-page detail view. You can keep one original in your app or on a CDN. Tako resizes it when a browser requests a particular width and caches the result on your server.

**Update for existing apps.** An earlier version of this article described signed, private transforms. The current [Images guide](/docs/images/) covers the public optimizer used below. Anyone with the URL can request the result. Keep private attachments out of the optimizer, including signed download URLs. For a private object, authorize the reader and use [Storage](/docs/storage/) to issue a direct signed download with `createDownloadUrl`.

<a id="one-helper-signs-the-contract"></a>

## Generate a public image URL

Suppose your app serves a product photo at `/images/backpack-v1.jpg`. The JavaScript helper `imageUrl` can generate a URL for a version up to 640 pixels wide.

```ts
import { imageUrl } from "tako.sh";

const photo = imageUrl("/images/backpack-v1.jpg", { width: 640 });
```

The returned path goes in the image's `src` attribute.

```txt
/_tako/image?src=%2Fimages%2Fbackpack-v1.jpg&w=640
```

The helper only builds the URL. When the browser requests it through your app's Tako hostname, `tako-server` checks the source and output settings against your configuration. A Go or Rust app can generate the same URL with a query encoder. The [Images guide](/docs/images/#generate-an-image-url) shows examples in all three languages.

<a id="resize-crop-and-format-without-a-side-service"></a>

## Choose a width for each screen

A 640-pixel image can look soft on a high-density screen and waste bandwidth on a narrow one. For a gallery column that fills the viewport up to 640 CSS pixels, `imageSrcSet` gives the browser several widths to choose from.

```ts
import { imageSrcSet } from "tako.sh";

const gallery = imageSrcSet("/images/backpack-v1.jpg", { width: 640 });
```

Use `gallery.src`, `gallery.srcSet`, and `gallery.sizes` as the image's `src`, `srcset`, and `sizes` attributes. The browser can choose among 320, 640, 960, and 1200 pixels. The 640-pixel URL also works as the fallback.

Resizing preserves the original aspect ratio and never enlarges a smaller image. An 800-pixel original stays 800 pixels wide even if the browser requests 1200. For a square thumbnail, use a square container and CSS `object-fit: cover`. The public endpoint accepts width, quality, and format. It has no height, fit, or crop parameters.

## Allow a CDN and enable AVIF

Local paths default to `/**`. Remote sources are disabled by default. This [`tako.toml`](/docs/tako-toml/#images) configuration restricts local sources to your public photos, allows one CDN directory, and adds AVIF alongside WebP.

```toml
[images]
local_patterns = ["/images/**"]
remote_patterns = ["https://cdn.example.com/products/**"]
formats = ["webp", "avif"]
```

Replace the example host with your public CDN in both the configuration and the helper call. With AVIF enabled, you can request it explicitly for a still image.

```ts
import { imageUrl } from "tako.sh";

const detail = imageUrl("https://cdn.example.com/products/backpack-v1.jpg", {
  width: 1200,
  format: "avif",
});
```

If you omit `format`, Tako chooses from the allowed formats using the browser's `Accept` header. WebP is the only format enabled by default. The default quality is 75. The JavaScript helpers accept widths of 320, 640, 960, 1200, and 1920 pixels. If you narrow the server's `sizes` list, make sure every candidate you generate is still allowed.

## Why this belongs in Tako

The app chooses the photo and the layout. The proxy handles the work that would otherwise require another service, from checking source URLs to caching optimized variants.

```d2
direction: right

browser: Browser {
  style.fill: "#9BC4B6"
}
proxy: "Tako proxy\n/_tako/image" {
  style.fill: "#E88783"
}
source: "Public file, app or CDN" {
  style.fill: "#FFF9F4"
  style.stroke: "#2F2A44"
}
worker: "Image worker" {
  style.fill: "#9BC4B6"
}

browser -> proxy: "Request a width"
proxy -> source: "Load allowed source"
proxy -> worker: "Resize on cache miss"
worker -> proxy: "Return optimized bytes"
proxy -> browser: "Image + cache headers"
```

For a local path, Tako first looks for a static file and then asks the app backend. For an allowed HTTP(S) source, Tako rejects private and local network destinations and refuses redirects. Use a dedicated public directory so that the source rules are easy to check.

The optimizer reads JPEG, PNG, GIF, WebP, and AVIF sources. Animated GIF and WebP inputs keep their animation and produce animated WebP, even when AVIF was requested. The server keeps transformed variants in a [separate disk cache](/docs/images/#server-transform-cache), so repeat requests can skip resizing and encoding.

<a id="the-shape-we-wanted"></a>

## Verify the response and replace a photo

After [deploying the app](/docs/deployment/), use `curl -I` to inspect the response headers. Substitute your own hostname and the URL-encoded path to a public JPEG in your app.

```sh
curl -I 'https://shop.example.com/_tako/image?src=%2Fimages%2Fbackpack-v1.jpg&w=640&f=webp'
```

Check for a `200` response, `Content-Type: image/webp`, and `Cache-Control: public, max-age=31536000, immutable`. These headers let browsers and shared caches reuse an optimized variant for a year. When you replace the original, publish it under a new name such as `backpack-v2.jpg` and update the source in your app. That gives the browser a new URL immediately.
