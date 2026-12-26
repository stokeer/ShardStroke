# Roadmap

ShardStroke is built from the bottom up: data → compositor → painting → viewport → bake → export → resources →
UI. A feature starts only when the layer it stands on is solid, and "done" means measured against the result of
the original project, not "looks similar".

## Where it stands (0.1.x preview)

| Area | State |
|---|---|
| Opening projects of the industry-standard texturing software, its materials, meshes | Works: layer stack, masks, fills, effects and the saved texture sets; meshes from FBX, glTF, USD, OBJ, PLY, STL, 3MF, COLLADA, Alembic |
| Layer compositor (blend modes, masks, fills, levels) | Most blend modes and effects done; height, opacity and user channels in progress |
| Procedurals (generators, filters) | Own GPU filters and generators for new projects; Chimera runs compiled graphs natively (in progress); exact results when a material authoring tool is installed (optional) |
| Procedural materials (Penumbra) | Node graph editor (121 node types), per-pixel functions (65 more), a stamp map, subgraphs, material wires, ready-made materials, live thumbnails, 2D view and 3D preview; procedural layers linked to their graph; save as material; linked copies |
| Painting | Paint layers with colour, height, roughness and metallic, all shown live while painting and measured against the reference; pen pressure (Windows Ink, Wintab); angle, follow path, jitter; own alphas and image alphas; brush outline in the viewport. Symmetry, lazy mouse and the remaining tools still to come |
| Projections | UV, planar (decals), tri-planar, spherical and cylindrical, editable in the panel and movable in the viewport; warp still to come |
| Viewport | Real-time PBR (HDRI, bloom, tone mapping, MSAA) and a path tracer |
| Colour management | OpenColorIO configurations (ACES with an ACEScg working space built in, or your own file) and ICC profiles: per picture, per procedural output, picker, viewport and export. ACES 1.3 and ACES 2.0 views, standard and HDR |
| Bake (mesh maps) | Reads the maps saved in the project; GPU baker from the mesh or a high-poly source, per texture set |
| Export | Templates (Arma Reforger BCR/NMO, PBR Metallic Roughness, Unreal, Unity HDRP, glTF); PNG, TGA, JPEG, TIFF, BMP, EXR |
| Interface | Familiar layout with dockable panels, History, Log, Display and Shader settings, quick panel |
| Own project format | `.shard` save/open (layers and material graphs), autosave backups |
| Automation | Optional local MCP server for the material graphs (off by default, keyed, localhost only) |

## Next, in order

1. **Editable, measured base**: GPU compositor that re-evaluates only what changed (instant previews), the
   remaining blend modes and channels, resolution.
2. **Faithful content**: warp projection and projection manipulators, geometry masks picked in the viewport, padding, instance layers,
   a native procedural engine.
3. **Real painting**: the remaining channels (normal, opacity, emissive), the remaining tools (projection, material
   picker), symmetry, lazy mouse, quick mask, pressure curves, brush presets.
4. **See and produce**: display settings, shaders, shadows and ambient occlusion, UDIM.
5. **Complete shell**: full Layers panel, Texture Set Settings, layouts, New Project, welcome screen.

## Beyond the standard

| Idea | State |
|---|---|
| Progressive path tracer in the viewport (GPU BVH, environment importance sampling, edge-aware denoiser, Open Image Denoise when the view is still) | Working; OpenPBR materials and depth of field to come |
| Two render buttons in the viewport: real-time and full quality | Done |
| Quick panel on right click (colour, brush, recent colours and brushes), pinnable | Done |
| Viewport upscalers (FSR, DLSS, XeSS) | Planned |
| Real-time quality: GTAO, soft and contact shadows, SSR, area lights | Planned |
| Seam-aware painting and diffusion padding | Planned |
| Better colour/ID selection, mask logic operations | Planned |
| Project snapshots and versions, command palette (Ctrl+K) | Planned |
| Live preview of every resource in the shelf | Planned |
| Native node editor for procedurals | Working (Penumbra) |
| Own filter and generator library 2.0 (GPU, own random generator and sources) for new projects; imported projects keep a measured compatibility layer | First filters and generators working |
| Every brush channel live while painting, no waiting for the compositor | Done |
| Automation of the running app through MCP | Working for material graphs |
| Live link: reload exported textures in the game engine | Planned |
