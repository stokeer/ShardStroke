<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/brand/logo-horizontal-white.svg">
    <img src="docs/brand/logo-horizontal.svg" alt="ShardStroke" width="420">
  </picture>
</p>

<p align="center">
  <b>Create materials procedurally and paint them in 3D in the same environment, without switching tools.</b>
</p>

<p align="center">
  <a href="https://github.com/stokeer/ShardStroke/actions/workflows/test-build.yml"><img src="https://img.shields.io/github/actions/workflow/status/stokeer/ShardStroke/test-build.yml?branch=main&style=flat-square&label=build" alt="Build status"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache%202.0-6d28d9?style=flat-square" alt="Apache 2.0 license"></a>
  <img src="https://img.shields.io/badge/Rust-wgpu-6d28d9?style=flat-square" alt="Rust and wgpu">
  <img src="https://img.shields.io/badge/status-alpha-orange?style=flat-square" alt="Alpha">
</p>

<p align="center">
  <a href="https://github.com/stokeer/ShardStroke/releases"><b>Download</b></a> ·
  <a href="docs/STATUS.md"><b>Feature status</b></a> ·
  <a href="docs/ROADMAP.md"><b>Roadmap</b></a> ·
  <a href="#building-from-source"><b>Build it</b></a>
</p>

<p align="center">
  <img src="docs/images/hero.webp" alt="A textured vehicle in ShardStroke's path-traced viewport, with its texture sets on the left and its layer stack on the right" width="100%">
</p>

ShardStroke is an open-source 3D PBR texture painter. It opens projects made in the industry-standard texturing
software, reproduces their results measured layer by layer, and then goes further: a path-traced viewport, a native
procedural engine and a faster, more fluid workflow.

> [!WARNING]
> **Early preview (alpha).** Expect missing features and rough edges, and keep backups of your projects. Windows is
> the tested platform.

## See it

<table>
  <tr>
    <td width="50%"><img src="docs/images/split.webp" alt="The 3D view and the 2D texture view side by side"></td>
    <td width="50%"><img src="docs/images/material.webp" alt="The material graph editor with its 3D preview and 2D view"></td>
  </tr>
  <tr>
    <td><b>Paint in 3D and 2D.</b> A stroke shows live in both views.</td>
    <td><b>Build materials in the same app.</b> A node graph with live thumbnails and a 3D preview.</td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/images/bake.webp" alt="Bake mode showing a normal map on the model and in texture space"></td>
    <td width="50%"><img src="docs/images/pathtraced.webp" alt="Close view of the path-traced vehicle"></td>
  </tr>
  <tr>
    <td><b>Bake mesh maps.</b> On the GPU, from the mesh itself or a high-poly source.</td>
    <td><b>Path-traced viewport.</b> Refines while the view is still, with an optional AI denoiser.</td>
  </tr>
</table>

## Highlights

**Painting**
- Colour, height, roughness and metallic in one stroke, all live while you draw
- Paint, eraser, polygon fill, smudge and clone, on paint layers and on masks
- Pen pressure (Windows Ink and Wintab), mirror symmetry, lazy mouse, straight lines, jitter, custom alphas

**Layers and materials**
- Layer stack with masks, fills, generators, filters and anchor points
- UV, planar, tri-planar, spherical and cylindrical projections, movable in the viewport
- Smart materials, smart masks and geometry masks
- Procedural layers that stay linked to their material graph

**Compatibility**
- Opens existing projects with their layers, masks, effects and painted strokes
- Imports FBX, glTF, USD, OBJ, PLY, STL, 3MF, COLLADA and Alembic meshes
- Industry-standard shortcuts, so existing muscle memory works

**Colour**
- OpenColorIO (ACES with an ACEScg working space, or your own configuration) and ICC profiles
- Colour space per picture, per procedural output and per exported file
- Managed colour picker with swatches that stay between projects

**Speed**
- Only what an edit changed is composed again
- Own GPU filters and generators for new projects

What works today, tool by tool, is in the [feature status](docs/STATUS.md).

## Download

Windows builds are on the [releases page](https://github.com/stokeer/ShardStroke/releases).

| Build | What it is |
|---|---|
| **Numbered previews** | Tested snapshots |
| **`test` pre-release** | Rebuilt automatically from every change to `main`: the newest, and it may be broken |

## What is inside

| Codename | Area |
|---|---|
| **Umbra** | Painting: layer stack, brushes, masks, viewport |
| **Penumbra** | Procedural material authoring |
| **Chimera** | The procedural engine: runs compiled procedural graphs without an external renderer (in progress) |

An optional local MCP server can drive the material graphs of the running app. It is off by default.

## Building from source

Requirements: a recent stable Rust toolchain and a GPU with Vulkan, DirectX 12 or Metal support.

```
cargo build --release
cargo run --release -p shard-app -- [--obj MESH.obj] [--project FILE]
```

The optional AI denoiser needs the Open Image Denoise DLLs in `third_party/oidn/bin/`
(see [`third_party/oidn/README.md`](third_party/oidn/README.md)); release packages include them.

### Controls

| Action | Input |
|---|---|
| Paint (on a paint layer or an open mask) | LMB |
| Orbit / zoom / pan | Alt+LMB / Alt+RMB or wheel / Alt+MMB |
| Brush size | `[` `]` |
| Paint / eraser | `1` / `2` |
| Polygon fill / smudge | `4` / `5` |
| Clone, relative / absolute | `6` / `Ctrl+6` (`V`+click sets the source) |
| 3D and 2D / 3D only / 2D only / swap | `F1` / `F2` / `F3` / `F4` |
| Next / previous channel | `C` / `Shift+C` |
| Mesh map view / material view | `B` / `M` |
| Frame mesh | `F` |
| Export textures | `Ctrl+Shift+E` |
| Bake mesh maps / painting mode / rendering mode | `F8` / `F9` / `F10` |

Headless render for visual checks: `shard-app --shot out.png --size 960x540 --project FILE`.

## Development

```
cargo test --release                     # corpus tests run when SHARD_CORPUS is set
target/release/shard-dump FILE           # list the members of a project file
target/release/shard-dump FILE member    # decode a member to JSON
```

`SHARD_CORPUS` points to a folder of test projects; without it the corpus tests are skipped. Test projects and
their exports are not part of the repository.

<details>
<summary><b>Code layout</b></summary>

| Crate | Purpose |
|---|---|
| `shard-formats` | File readers: project containers, material interfaces, compiled procedural graphs, mesh scenes |
| `shard-model` | Layer-stack model and project importer |
| `shard-compose` | CPU reference compositor, own filters and generators, the Penumbra graph evaluator and the Chimera graph interpreter (ground truth for the GPU path) |
| `shard-gpu` | GPU compute compositing, checked against the CPU compositor |
| `shard-engine` | Headless engine: project loading, mesh import, strokes, bitmaps, composition, mesh map baking, `shard-measure`, `shard-bake` |
| `shard-app` | Application: wgpu viewport, texture-space painting, material graph editor, UI |
| `shard-mcp` | MCP server (stdio) that drives the running application's material graphs |

</details>

### Principles

- **Foundation first.** A feature starts only when the layer it stands on is solid.
- **Measured, not "looks similar".** Behaviour is matched layer by layer, mask by mask, against reference exports.
- **Fast and fluid.** Every preview (masks, generators, filters) must respond instantly.

## Interoperability and licensing

- ShardStroke reads the **data files** users already own (projects, materials, presets) for interoperability.
  No third-party program, engine or library is used, modified or redistributed.
- No third-party assets or project data are part of this repository.
- When a material authoring tool with a command-line renderer is installed, it can be used as an optional external
  tool. It is never bundled.
- ShardStroke is an independent project, not affiliated with any other software vendor. See [`NOTICE`](NOTICE).

Licensed under the [Apache License 2.0](LICENSE). Bundled open-source components and their licences are listed in
[`NOTICE`](NOTICE).
