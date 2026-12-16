#!/usr/bin/env bun
/// Package one trusted, static benchmark program identically for OCI and Podman.
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import {
  archive,
  encoded,
  parseTar,
  sha256Hex,
} from "../archive.ts";

function store(
  objects: string,
  kind: string,
  data: Buffer,
): { mediaType: string; digest: string; size: number } {
  const sha = sha256Hex(data);
  writeFileSync(join(objects, sha), data);
  return {
    mediaType: `application/vnd.oci.image.${kind}`,
    digest: `sha256:${sha}`,
    size: data.length,
  };
}

export function build(out: string, name: string, arch: string): void {
  const app = name === "job" ? "release-job" : `${name}-http`;
  const tag = `localhost/tako-bench-${name}:latest`;
  const binary = readFileSync(join(out, app));
  const layout = join(out, `${name}-oci`);
  const objects = join(layout, "blobs", "sha256");
  mkdirSync(objects, { recursive: true });

  const platform = { os: "linux", architecture: arch };
  const layer = archive([{ name: app, content: binary, mode: 0o755 }]);
  const desc = store(objects, "layer.v1.tar", layer);
  const config = encoded({
    ...platform,
    config: { Entrypoint: [`/${app}`], ExposedPorts: { "3000/tcp": {} } },
    rootfs: { type: "layers", diff_ids: [desc.digest] },
    history: [{ created_by: `COPY ${app} /${app}` }],
  });
  const manifest = encoded({
    schemaVersion: 2,
    mediaType: "application/vnd.oci.image.manifest.v1+json",
    config: store(objects, "config.v1+json", config),
    layers: [desc],
  });
  const entry: Record<string, any> = store(
    objects,
    "manifest.v1+json",
    manifest,
  );
  entry.platform = platform;
  entry.annotations = { "org.opencontainers.image.ref.name": "latest" };
  writeFileSync(
    join(layout, "oci-layout"),
    encoded({ imageLayoutVersion: "1.0.0" }),
  );
  const indexPath = join(layout, "index.json");
  writeFileSync(
    indexPath,
    encoded({ schemaVersion: 2, manifests: [entry] }),
  );

  const docker = join(out, `${name}-image.tar`);
  const configName = `${sha256Hex(config)}.json`;
  const layerName = `${sha256Hex(layer)}/layer.tar`;
  const dockerManifest = [
    { Config: configName, Layers: [layerName], RepoTags: [tag] },
  ];
  writeFileSync(
    docker,
    archive([
      {
        name: "manifest.json",
        content: encoded(dockerManifest),
        mode: 0o644,
      },
      { name: configName, content: config, mode: 0o644 },
      { name: layerName, content: layer, mode: 0o644 },
    ]),
  );

  const read = (ref: { digest: string; size: number }): Buffer => {
    const sha = ref.digest.split(":")[1]!;
    const data = readFileSync(join(objects, sha));
    if (sha256Hex(data) !== sha || data.length !== ref.size) {
      throw new Error(`corrupt OCI object ${sha}`);
    }
    return data;
  };

  if (name === "sdk" || name === "proc") {
    // Tako's import format has a fixed member order, independent of
    // Docker-save names. It shares the exact same config and layer.
    const transport = [
      { Config: "config.json", RepoTags: [], Layers: ["layers/0.tar"] },
    ];
    writeFileSync(
      join(out, `${name}-tako.tar`),
      archive([
        {
          name: "manifest.json",
          content: encoded(transport),
          mode: 0o644,
        },
        { name: "config.json", content: config, mode: 0o644 },
        { name: "layers/0.tar", content: layer, mode: 0o644 },
      ]),
    );
    writeFileSync(join(out, `${name}-config-id`), `sha256:${sha256Hex(config)}`);
  }

  // Verify on-disk identities before using these files for timed comparisons.
  const image = JSON.parse(
    read(JSON.parse(readFileSync(indexPath, "utf8")).manifests[0]).toString(),
  );
  const stored = read(image.layers[0]);
  const metadata = read(image.config);
  if (
    JSON.stringify(JSON.parse(metadata.toString()).rootfs.diff_ids) !==
    JSON.stringify([`sha256:${sha256Hex(stored)}`])
  ) {
    throw new Error("OCI layer mismatch");
  }
  const dockerMembers = parseTar(readFileSync(docker));
  const dockerManifestMember = dockerMembers.find(
    (member) => member.name === "manifest.json",
  );
  if (!dockerManifestMember) throw new Error("Docker manifest missing");
  const dockerInfo = JSON.parse(dockerManifestMember.content.toString())[0];
  const dockerConfig = dockerMembers.find(
    (member) => member.name === dockerInfo.Config,
  );
  const dockerLayer = dockerMembers.find(
    (member) => member.name === dockerInfo.Layers[0],
  );
  if (
    !dockerConfig?.content.equals(metadata) ||
    !dockerLayer?.content.equals(stored)
  ) {
    throw new Error("Docker and OCI images differ");
  }
  const storedMembers = parseTar(stored);
  if (
    storedMembers.length !== 1 ||
    storedMembers[0]!.name !== app ||
    !storedMembers[0]!.content.equals(binary)
  ) {
    throw new Error("native and container programs differ");
  }
  console.log(
    JSON.stringify({
      image: tag,
      config: sha256Hex(metadata),
      binary: sha256Hex(binary),
    }),
  );
}

if (import.meta.main) {
  build(process.argv[2]!, process.argv[3]!, process.argv[4]!);
}
