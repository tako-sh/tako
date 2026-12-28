# Product

<!-- impeccable:product-schema 1 -->

## Platform

web

## Register

brand

## Users

Tako serves developers and teams who want to choose where their applications run, where their data lives, and who can deploy.

- **Developers and operators** need a consistent workflow from local development through production. They may run services in a cloud account, on dedicated machines, or across multiple providers. The same project should work from a laptop and from CI.
- **The coding agents these teams delegate to** (Codex, Claude, and others) are an important access path. An agent may read the site, docs, `llms.txt`, and `SKILLS.md`, then migrate a project ("Move this project to tako.sh") or wire a feature in. Pages must work when an agent is the reader.

## Product Purpose

Tako is an open-source application platform for deploying and running applications on infrastructure you control.

A developer visiting the site should be able to identify a supported workload, run it locally, deploy it to a network, and understand how to operate it with teammates.

## Positioning

Lead with infrastructure control and the release workflow. Keep provider names, instance prices, and machine sizes out of the pitch. Give resource measurements in the context of a reproducible benchmark.

- **Control over infrastructure.** Teams choose their servers and keep their data, runtime access, and network keys.
- **A consistent release workflow.** Develop with local HTTPS, build from a laptop or CI, and roll out across servers with health checks and rollback.
- **Built-in application services.** Show real uses for durable workflows, realtime channels, and storage in application code.
- **Scoped collaboration.** Teams can delegate deployment access by environment. Tako Platform adds shared workspace administration and monitoring in Tako Console.

## Product Boundaries

- **Keep operations understandable.** A developer should be able to follow a release from build to rollback. A teammate joining the project should be able to do the same from the shared project file and their own credentials.
- **Offer one coherent workflow.** Choose thoughtful defaults and integrate the primitives. Add configuration only when it solves a concrete problem for the target user; avoid interchangeable infrastructure backends and a growing matrix of operating modes.
- **Keep full runtime power.** Users control their server and can run the processes and dependencies their applications need. Infrastructure ownership does not require Tako to expose every internal implementation choice as a setting.
- **Keep multi-server support bounded.** Running the same application on multiple servers is supported. It is not a mandate to pursue enterprise orchestration, large worker fleets, or highly customizable infrastructure management.
- **Validate the market-fit hypothesis.** This audience and direction are the product thesis. Adoption, continued use, and concrete applications running on Tako must establish market fit; a broad feature list alone does not.

## Open Source and Platform

**Tako Open Source** is the CLI, SDKs and server runtime. Operators own their servers, network identities and deployment keys. They can use multiple servers and enroll collaborators directly without a Tako account.

**Tako Platform** adds team workspaces, access management, inventory and monitoring through **Tako Console**. Both offerings run workloads on the user's infrastructure. A workspace represents one native network. The browser can review a snapshot from a trusted CLI without receiving private keys or secret values. Importing inventory gives Console no authority to control a host. Native deployments, recovery and running workloads remain independent of Console availability.

An owner can explicitly delegate scoped access to Platform. Each server enforces its own maximum policy. Console can then authorize a contributor’s device for deployment or application secret sync in selected environments. Short-lived grants require a local device signature and expire after 15 minutes. Operators can withdraw trust directly without Console. Treat deployment rights as sensitive because deployed code can read runtime secrets.

Provisioning, autoscaling servers and automatic server updates are candidates for Tako Platform. Each needs explicit, revocable authority and an offline recovery path. Keep native application scale-to-zero available in Open Source. Design recovery, revocation and key ownership before promising encrypted secret sync across machines.

## Operating Context

- Brand surfaces: the website (landing, docs, performance), generated OG images, the GitHub repo's README banner and social preview, and the `tako` CLI's terminal output colors. A visual identity change applies to all of them, not only the website.
- The docs are moving to autogeneration (in progress as of October 2026). Hand-written pitch content, such as the former docs Intro (why Tako exists, what it does well, who it is for), belongs on the landing page.
- Installable agent skills in `.agents/skills/` and `sdk/javascript/skills/` are user-facing product surfaces.

## Brand Personality

Plainspoken, fast, owner-controlled.

The brand voice is practical and opinionated, with enough playfulness to feel human. Copy should sound like a developer explaining the shortest path that actually works. Proof matters: performance claims, platform claims, and future-looking statements should be grounded in docs, demos, benchmarks, or clear labels.

## Brand Commitments

- **The octopus mascot.** Tako (タコ) is octopus, and the octopus character stays in the logo. Its exact color is not binding.
- **Original accent colors.** Coral `#E88783` (text variant `#C4605C`), mint `#9BC4B6`, gold `#D6A63E`, and ink `#2F2A44` stay. The old warm-cream background is not part of this commitment.
- **Japanese roots, kept quiet.** "Built in Japan" and small Japanese touches stay as details. Japan is never the visual theme: the user rejected a noren-and-kamon direction (October 2026) as "too much Japanese screaming".
- **Open source.** "Open source will win" and the MIT license are part of the visible identity. Some dependencies, such as Pingora, are Apache-2.0.
- **Takosophy.** The three principles are binding: full control, unapologetically opinionated, and built for the impatient.

## Evidence on Hand

- **Public benchmark:** `/performance/` and `website/src/data/performance.ts` report HTTPS throughput, latency, error rates, and resource use. Cite the measured workload and concurrency alongside each result.
- **Live demo:** https://demo.tako.sh.
- **Recording:** an asciinema recording of `tako dev` (`RXUo8Wh5i1FQIo2x`).
- **For agents:** `llms.txt`, `SKILLS.md`, and the agent skills.
- **Absent:** there are no customer testimonials, logos, case studies, or pricing. Do not fabricate them.

## Anti-references

Avoid generic SaaS landing-page gloss: vague productivity claims, glassy blue-purple gradients, dashboard mockups with no product meaning, and button copy that could belong to any cloud platform.

Avoid fake command-line seriousness: glowing green-on-black consoles and terminal costume. A plain, monospace, document-like site with tables and simple outlined diagrams is the chosen direction (October 2026), not a violation.

Do not name the products or sites the design took inspiration from, in copy, docs, or design records. Factual product names that belong to Tako's story (dependencies such as Pingora, supported agents, cloud providers, benchmark comparisons) are fine.

Avoid benchmark bravado without public data. Performance language needs measured context, raw reports, or a clear next action.

Avoid dashboard chrome on brand pages. The default surface is marketing and documentation, not an admin console.

The user rejected the pre-redesign site as reading AI-generated (October 2026). That site used a warm cream ground, rounded cards everywhere, pill buttons, and a colored phrase in the headline.

## Design Principles

Show the path, then let users move. Lead with install, local development, server setup, deploy, and docs links instead of abstract positioning.

Make ownership feel easy, not ideological. "Your servers" is the promise, but the design should keep the work approachable.

Use proof where confidence is needed. Performance pages, deployment docs, and technical claims should surface measurements, constraints, and links.

Keep the site playful only where it helps memory. Visual quirks and casual labels should make Tako recognizable without obscuring commands or docs.

Treat docs as product UI. Navigation, code snippets, anchors, copy buttons, and tables need the same polish as the homepage.

## Accessibility & Inclusion

Target WCAG AA contrast for text and interactive controls. Preserve keyboard access, visible focus states, semantic headings, and useful link text.

Respect reduced-motion settings. Motion can add personality, but install paths, docs, and navigation must remain usable without animation.

Keep command examples readable on small screens. Long code and configuration snippets should scroll predictably without hiding copy actions or adjacent content.
