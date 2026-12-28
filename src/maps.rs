//! Which maps the game has loaded, and where the legacy dungeons are.
//!
//! The overworld is m60 tiles of 256 m (`m60_XX_ZZ_00`, XX east, ZZ north,
//! tile-local coordinates centred on the tile). A legacy dungeon (Stormveil
//! m10_00, Raya Lucaria m14_00, Leyndell m11_00...) is a map of its own,
//! drawn from afar by low-detail stand-ins in the overworld tiles; the
//! game's WorldMapLegacyConvParam pairs points in a dungeon with the same
//! points in the overworld. "Global" positions here are overworld metres:
//! (XX * 256 + x, y, ZZ * 256 + z).
//!
//! Shadow of the Erdtree's Realm of Shadow is a second overworld, m61, with
//! tiles of its own on the same grid (its legacy dungeons, Belurat m20_00,
//! Shadow Keep m21_00..., convert to m61 points). A flight's "world" is the
//! overworld it is in, 60 or 61; its global positions are that world's.

use eldenring::cs::{
    BlockId, BonfireWarpParam, CSEventFlagMan, CSWorldGeomMan, FieldArea, PlayerIns, SoloParamRepository, WorldMapLegacyConvParam,
};
#[cfg(feature = "debug-tools")]
use eldenring::cs::{MapDefaultInfoParam, PlayRegionParam};
use glam::Vec3;

use crate::log;

pub fn name(b: BlockId) -> String {
    format!("m{:02}_{:02}_{:02}_{:02}", b.area(), b.block(), b.region(), b.index())
}

/// A legacy dungeon map and where its origin is in the overworld.
#[derive(Debug, Clone, Copy)]
pub struct Legacy {
    pub block: BlockId,
    /// The dungeon's (0, 0, 0) as an overworld global position.
    pub origin: Vec3,
    /// The overworld it is in: 60, or 61 (the Realm of Shadow).
    pub world: u8,
}

/// The two overworlds: the Lands Between (60) and the Realm of Shadow (61).
pub fn is_world(area: u8) -> bool {
    area == 60 || area == 61
}

/// An overworld tile as it is up close, not one of the distant views (the
/// low half of the last number: 1, 2; the high half: a variant of the tile,
/// as around the Ashen Capital).
pub fn is_near_tile(b: BlockId) -> bool {
    is_world(b.area()) && b.index() & 0xf == 0
}

/// The overworld a map belongs to: the DLC's maps (areas 20-28, 40-43 and
/// 61) to the Realm of Shadow, the rest to the Lands Between.
pub fn world_of(b: BlockId) -> u8 {
    match b.area() {
        20..=29 | 40..=49 | 61 => 61,
        _ => 60,
    }
}

/// Every legacy dungeon block that WorldMapLegacyConvParam ties to the
/// overworld (one entry per block, from its first row).
pub fn legacy_maps() -> Vec<Legacy> {
    let Some(repo) = crate::game::instance::<SoloParamRepository>() else { return Vec::new() };
    let mut out: Vec<Legacy> = Vec::new();
    for (_, r) in repo.rows::<WorldMapLegacyConvParam>() {
        if is_world(r.src_area_no()) || !is_world(r.dst_area_no()) {
            continue;
        }
        let block = BlockId::from_parts(r.src_area_no(), r.src_grid_x_no(), r.src_grid_z_no(), 0);
        if out.iter().any(|l| l.block.0 == block.0) {
            continue;
        }
        let src = Vec3::new(r.src_pos_x(), r.src_pos_y(), r.src_pos_z());
        let dst = Vec3::new(
            r.dst_grid_x_no() as f32 * 256.0 + r.dst_pos_x(),
            r.dst_pos_y(),
            r.dst_grid_z_no() as f32 * 256.0 + r.dst_pos_z(),
        );
        out.push(Legacy { block, origin: dst - src, world: r.dst_area_no() });
    }
    out
}

/// The maps whose geometry is loaded now (CSWorldGeomMan's blocks).
pub fn loaded() -> Vec<BlockId> {
    let Some(man) = crate::game::instance::<CSWorldGeomMan>() else { return Vec::new() };
    let mut v: Vec<BlockId> = man.blocks.iter().map(|p| p.first).collect();
    v.sort_by_key(|b| b.0);
    v
}

/// Test (`set dump_maps 1`): every MapDefaultInfoParam row, the per-map
/// music and ambience ("place" switches) and the distances at which a map's
/// detailed version takes over from its low-detail one.
#[cfg(feature = "debug-tools")]
pub fn dump_map_info() {
    let Some(repo) = crate::game::instance::<SoloParamRepository>() else { return };
    let mut n = 0;
    for (id, r) in repo.rows::<MapDefaultInfoParam>() {
        n += 1;
        log!(
            "map info {id}: bgm place {} env place {} sound bank {} indoor {} lo/hi border xz {:.0} y {:.0} play {:.0}",
            r.bgm_place_info(),
            r.env_place_info(),
            r.map_additional_sound_bank_id(),
            r.sound_indoor_type(),
            r.map_lo_hi_change_border_dist_xz(),
            r.map_lo_hi_change_border_dist_y(),
            r.map_lo_hi_change_play_dist()
        );
    }
    log!("map info: {n} rows");
}

/// Test (`set dump_regions 1`): every PlayRegionParam row (the map each
/// play region belongs to).
#[cfg(feature = "debug-tools")]
pub fn dump_play_regions() {
    let Some(repo) = crate::game::instance::<SoloParamRepository>() else { return };
    let mut n = 0;
    for (id, r) in repo.rows::<PlayRegionParam>() {
        n += 1;
        log!(
            "play region {id}: m{:02}_{:02}_{:02} at ({:.0}, {:.0}, {:.0}) boss area {}",
            r.area_no(),
            r.grid_x_no(),
            r.grid_z_no(),
            r.pos_x(),
            r.pos_y(),
            r.pos_z(),
            r.boss_area_id()
        );
    }
    log!("play regions: {n} rows");
}

/// Test (`set dump_materials 1`): every HitMtrlParam row (the materials of
/// the surfaces characters stand on) with its on-hit SpEffects.
#[cfg(feature = "debug-tools")]
pub fn dump_materials() {
    use eldenring::cs::HitMtrlParam;
    let Some(repo) = crate::game::instance::<SoloParamRepository>() else { return };
    let mut n = 0;
    for (id, r) in repo.rows::<HitMtrlParam>() {
        n += 1;
        log!(
            "material {id}: on hit {} {}, foot effect height {} dir {}, floor height {}, no fall damage {}, hardness {}, sound {}",
            r.sp_effect_id_on_hit0(),
            r.sp_effect_id_on_hit1(),
            r.foot_effect_height_type(),
            r.foot_effect_dir_type(),
            r.floor_height_type(),
            r.disable_fall_damage(),
            r.hardness_type(),
            r.ai_volume_rate()
        );
    }
    log!("{n} materials");
    // The SpEffects they apply, and the ones those lead to.
    use eldenring::cs::SpEffectParam;
    let mut todo: Vec<i32> = repo.rows::<HitMtrlParam>().flat_map(|(_, r)| [r.sp_effect_id_on_hit0(), r.sp_effect_id_on_hit1()]).filter(|e| *e > 0).collect();
    let mut seen: Vec<i32> = Vec::new();
    while let Some(id) = todo.pop() {
        if seen.contains(&id) || seen.len() > 40 {
            continue;
        }
        seen.push(id);
        let Some(e) = repo.get::<SpEffectParam>(id as u32) else {
            log!("sp effect {id}: no row");
            continue;
        };
        log!(
            "sp effect {id}: hp rate {} point {}, fire {}, poison {}, rot {}, frost {}, state {}, time {}, interval {}, cycle {}, replace {}, accumulate {} over {} -> {}, vfx {}",
            e.change_hp_rate(),
            e.change_hp_point(),
            e.fire_attack_power(),
            e.poizon_attack_power(),
            e.disease_attack_power(),
            e.freeze_attack_power(),
            e.state_info(),
            e.effect_endurance(),
            e.motion_interval(),
            e.cycle_occurrence_sp_effect_id(),
            e.replace_sp_effect_id(),
            e.accumu_val(),
            e.accumu_over_val(),
            e.accumu_over_fire_id(),
            e.vfx_id()
        );
        for next in [e.cycle_occurrence_sp_effect_id(), e.replace_sp_effect_id(), e.accumu_over_fire_id()] {
            if next > 0 {
                todo.push(next);
            }
        }
    }
}

/// The floor materials that are water or lava (`water.rs` says how they
/// were found).
pub fn liquid_materials() -> Vec<(i32, crate::water::Liquid)> {
    use crate::water::Liquid;
    use eldenring::cs::HitMtrlParam;
    let Some(repo) = crate::game::instance::<SoloParamRepository>() else { return Vec::new() };
    repo.rows::<HitMtrlParam>()
        .filter_map(|(id, r)| {
            let foot = r.foot_effect_height_type();
            if r.sp_effect_id_on_hit0() == 4190 || r.sp_effect_id_on_hit1() == 4190 || id == 23 {
                Some((id as i32, Liquid::Water(0.15 + 0.2 * foot as f32)))
            } else if foot == 2 && r.floor_height_type() == 1 {
                Some((id as i32, Liquid::Lava))
            } else {
                None
            }
        })
        .collect()
}

/// The game's own warp to a grace, asked for as EMEVD's WarpPlayer does it
/// (the grace's map and entity in GameMan, and the request flag), with its
/// loading screen. False: no GameMan.
pub fn warp(map: BlockId, entity: u32) -> bool {
    let Some(gm) = crate::game::instance::<eldenring::cs::GameMan>() else { return false };
    gm.move_map_target = map;
    gm.initial_area_entity_id = entity;
    gm.warp_requested = true;
    true
}

/// The lit grace nearest to `at` (overworld metres) in the dungeon `home`, or
/// in the overworld that `home` is a tile of: its map, place and entity.
pub fn lit_grace_near(home: BlockId, at: Vec3) -> Option<(BlockId, Vec3, u32)> {
    let repo = crate::game::instance::<SoloParamRepository>()?;
    let world = is_world(home.area());
    let dungeon = legacy_maps().into_iter().find(|l| l.block.0 == home.0).map(|l| l.origin);
    repo.rows::<BonfireWarpParam>()
        .filter(|(id, r)| *id != 0 && r.eventflag_id() != 0 && event_flag(r.eventflag_id()))
        .filter_map(|(_, r)| {
            let map = BlockId::from_parts(r.area_no(), r.grid_x_no(), r.grid_z_no(), 0);
            let origin = match dungeon {
                None if world && map.area() == home.area() => Vec3::new(map.block() as f32 * 256.0, 0.0, map.region() as f32 * 256.0),
                Some(origin) if map.0 == home.0 => origin,
                _ => return None,
            };
            Some((map, origin + Vec3::new(r.pos_x(), r.pos_y(), r.pos_z()), r.bonfire_entity_id()))
        })
        .min_by(|a, b| a.1.distance(at).total_cmp(&b.1.distance(at)))
}

/// Test (`warp <row>` in a script, on foot): the game's own warp. It lands
/// at the last grace rested at, not at the row's, from some places: enough
/// to start a test in the overworld.
#[cfg(feature = "debug-tools")]
pub fn warp_to_grace(row: u32) -> Option<WarpTarget> {
    let repo = crate::game::instance::<SoloParamRepository>()?;
    let Some((_, r)) = repo.rows::<BonfireWarpParam>().find(|(id, _)| *id == row) else {
        log!("autotest: warp: no grace row {row}");
        return None;
    };
    let map = BlockId::from_parts(r.area_no(), r.grid_x_no(), r.grid_z_no(), 0);
    let lit = r.eventflag_id() != 0 && event_flag(r.eventflag_id());
    if !warp(map, r.bonfire_entity_id()) {
        return None;
    }
    log!(
        "autotest: warp to grace {row} (entity {}) in {}{}",
        r.bonfire_entity_id(),
        name(map),
        if lit { "" } else { " (not lit in this save: the game may land at the last grace rested at)" }
    );
    Some(WarpTarget { row, map, local: Vec3::new(r.pos_x(), r.pos_y(), r.pos_z()) })
}

/// Where a `warp` should land: the grace's map and its position there.
#[cfg(feature = "debug-tools")]
#[derive(Debug, Clone, Copy)]
pub struct WarpTarget {
    pub row: u32,
    pub map: BlockId,
    pub local: Vec3,
}

#[cfg(feature = "debug-tools")]
impl WarpTarget {
    /// How far a character in `block` at `pos` (that block's own
    /// coordinates) is from the grace: across tiles in an overworld, in the
    /// same map otherwise; None in another map.
    pub fn distance(&self, block: BlockId, pos: Vec3) -> Option<f32> {
        let world = |b: BlockId, p: Vec3| Vec3::new(b.block() as f32 * 256.0 + p.x, p.y, b.region() as f32 * 256.0 + p.z);
        if is_world(self.map.area()) && block.area() == self.map.area() && block.index() == 0 {
            Some(world(block, pos).distance(world(self.map, self.local)))
        } else if block.0 == self.map.0 {
            Some(pos.distance(self.local))
        } else {
            None
        }
    }
}

/// Test (`set dump_graces 1`): every site of grace (BonfireWarpParam) with
/// its map, its text id and where it is in overworld metres.
#[cfg(feature = "debug-tools")]
pub fn dump_graces() {
    let Some(repo) = crate::game::instance::<SoloParamRepository>() else { return };
    let legacy = legacy_maps();
    let mut n = 0;
    for (id, r) in repo.rows::<BonfireWarpParam>() {
        n += 1;
        let local = Vec3::new(r.pos_x(), r.pos_y(), r.pos_z());
        let global = if is_world(r.area_no()) {
            Some(Vec3::new(r.grid_x_no() as f32 * 256.0, 0.0, r.grid_z_no() as f32 * 256.0) + local)
        } else {
            legacy
                .iter()
                .find(|l| l.block.area() == r.area_no() && l.block.block() == r.grid_x_no())
                .map(|l| l.origin + local)
        };
        log!(
            "grace {id}: m{:02}_{:02}_{:02} text {} entity {} flag {} lit {} at {:.1?}, overworld {:.1?}",
            r.area_no(),
            r.grid_x_no(),
            r.grid_z_no(),
            r.text_id1(),
            r.bonfire_entity_id(),
            r.eventflag_id(),
            r.eventflag_id() != 0 && event_flag(r.eventflag_id()),
            local,
            global
        );
    }
    log!("graces: {n} rows");
    // Which maps WorldMapLegacyConvParam ties to which world (m60, m61).
    let mut seen: Vec<(i32, u8, u32)> = Vec::new();
    for (id, r) in repo.rows::<WorldMapLegacyConvParam>() {
        let src = BlockId::from_parts(r.src_area_no(), r.src_grid_x_no(), r.src_grid_z_no(), 0);
        let dst = BlockId::from_parts(r.dst_area_no(), r.dst_grid_x_no(), r.dst_grid_z_no(), 0);
        if let Some(e) = seen.iter_mut().find(|e| e.0 == src.0 && e.1 == r.dst_area_no()) {
            e.2 += 1;
            continue;
        }
        seen.push((src.0, r.dst_area_no(), 1));
        log!(
            "legacy conversion {id}: {} {:.1?} -> {} {:.1?}",
            name(src),
            Vec3::new(r.src_pos_x(), r.src_pos_y(), r.src_pos_z()),
            name(dst),
            Vec3::new(r.dst_pos_x(), r.dst_pos_y(), r.dst_pos_z())
        );
    }
    log!("legacy conversions: {} map pairs", seen.len());
}

/// A site of grace inside a legacy dungeon that WorldMapLegacyConvParam
/// ties to the overworld. A grace stands on a floor of its dungeon: a place
/// the character can stand to make the game take that dungeon as the one
/// it is in.
#[derive(Debug, Clone, Copy)]
pub struct LegacyGrace {
    pub map: BlockId,
    /// Overworld metres.
    pub pos: Vec3,
    /// Set once the player has lit it.
    pub flag: u32,
}

pub fn legacy_graces() -> Vec<LegacyGrace> {
    let Some(repo) = crate::game::instance::<SoloParamRepository>() else { return Vec::new() };
    let legacy = legacy_maps();
    let mut out = Vec::new();
    for (id, r) in repo.rows::<BonfireWarpParam>() {
        // Row 0 is a placeholder (no floor under it in Stormveil).
        if id == 0 || is_world(r.area_no()) || r.eventflag_id() == 0 {
            continue;
        }
        let block = BlockId::from_parts(r.area_no(), r.grid_x_no(), r.grid_z_no(), 0);
        if let Some(l) = legacy.iter().find(|l| l.block.0 == block.0) {
            out.push(LegacyGrace {
                map: block,
                pos: l.origin + Vec3::new(r.pos_x(), r.pos_y(), r.pos_z()),
                flag: r.eventflag_id(),
            });
        }
    }
    out
}

/// The overworlds' sites of grace (m60 and m61; the map says which),
/// overworld metres.
pub fn overworld_graces() -> Vec<LegacyGrace> {
    let Some(repo) = crate::game::instance::<SoloParamRepository>() else { return Vec::new() };
    let mut out = Vec::new();
    for (id, r) in repo.rows::<BonfireWarpParam>() {
        if id == 0 || !is_world(r.area_no()) || r.eventflag_id() == 0 {
            continue;
        }
        out.push(LegacyGrace {
            map: BlockId::from_parts(r.area_no(), r.grid_x_no(), r.grid_z_no(), 0),
            pos: Vec3::new(r.grid_x_no() as f32 * 256.0 + r.pos_x(), r.pos_y(), r.grid_z_no() as f32 * 256.0 + r.pos_z()),
            flag: r.eventflag_id(),
        });
    }
    out
}

/// An event flag (a lit grace, a defeated boss...).
pub fn event_flag(flag: u32) -> bool {
    match crate::game::instance::<CSEventFlagMan>() {
        Some(m) => m.virtual_memory_flag.get_flag(flag),
        None => false,
    }
}

/// The map of a collision handle (its high 32 bits).
pub fn hit_block(hit: u64) -> BlockId {
    BlockId((hit >> 32) as i32)
}

/// A collision handle (FieldInsHandle: selector, then the map) as text:
/// `Hit` (a map collision) or `HitGeom` (an asset's), its index and map.
pub fn hit_name(hit: u64) -> String {
    if hit == u64::MAX {
        return "none".into();
    }
    let sel = hit as u32;
    let kind = match sel >> 28 {
        0 => "Hit",
        8 => "HitGeom",
        _ => "other",
    };
    format!("{kind} {} in {}", sel & 0xF_FFFF, name(BlockId((hit >> 32) as i32)))
}

/// The handle of the collision the character stands on, as the game keeps it.
pub fn current_hit(pl: &PlayerIns) -> u64 {
    unsafe { *((&pl.chr_ins as *const _ as *const u8).add(0x2C8) as *const u64) }
}


/// Where the game thinks the player is, beyond the block: the area name
/// (FieldArea), the play region, the character's block origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Region {
    place_name: i32,
    save_name: i32,
    play_region: u32,
    player_play_region: u32,
    block_origin: i32,
    /// ChrIns.block_id: the map of the collision the game found under the
    /// character (it changes only when the character is near the ground).
    chr_block: i32,
    /// The collision the game takes the character to stand on (a handle at
    /// ChrIns + 0x2C8, exe 2.7.2.0: written by the function at 0x1403F6B..,
    /// which also copies the collision's draw groups into the character).
    hit: u64,
}

/// The maps loaded since (`added`) and gone since a list of map ids, by
/// name, in their lists' order.
fn loaded_diff(before: &[i32], now: &[BlockId]) -> (Vec<String>, Vec<String>) {
    let added = now.iter().filter(|b| !before.contains(&b.0)).map(|b| name(*b)).collect();
    let gone = before.iter().filter(|id| !now.iter().any(|b| b.0 == **id)).map(|id| name(BlockId(*id))).collect();
    (added, gone)
}

/// Logs the loaded maps, the player's block and region when they change.
#[derive(Default)]
pub struct Watch {
    loaded: Vec<i32>,
    player: Option<i32>,
    region: Option<Region>,
    next: f64,
    dumped: bool,
}

impl Watch {
    pub fn tick(&mut self, pl: &PlayerIns, flying: bool) {
        let player_block = pl.current_block_id;
        let now = log::elapsed();
        if now < self.next {
            return;
        }
        self.next = now + 0.5;
        if !self.dumped {
            self.dumped = true;
            for l in legacy_maps() {
                log!("legacy map {} has its origin at overworld {:.0?}", name(l.block), l.origin);
            }
        }
        // During a flight the mod writes the block itself.
        if !flying && self.player != Some(player_block.0) {
            self.player = Some(player_block.0);
            log!("player's block: {}", name(player_block));
        }
        if let Some(fa) = crate::game::instance::<FieldArea>() {
            let r = Region {
                place_name: fa.map_place_name_id,
                save_name: fa.save_map_name_id,
                play_region: fa.current_play_region_id,
                player_play_region: pl.play_region_id,
                block_origin: pl.chr_ins.block_origin.0,
                chr_block: pl.chr_ins.block_id.0,
                hit: current_hit(pl),
            };
            if self.region != Some(r) {
                self.region = Some(r);
                log!(
                    "region: place name {} (save name {}), play region {} (player's {}), block origin {}, chr block {}, hit {:#x}",
                    r.place_name,
                    r.save_name,
                    r.play_region,
                    r.player_play_region,
                    name(BlockId(r.block_origin)),
                    name(BlockId(r.chr_block)),
                    r.hit
                );
            }
        }
        let now_loaded = loaded();
        let ids: Vec<i32> = now_loaded.iter().map(|b| b.0).collect();
        if ids != self.loaded {
            let (added, gone) = loaded_diff(&self.loaded, &now_loaded);
            if self.loaded.is_empty() {
                log!("loaded maps: {}", now_loaded.iter().map(|b| name(*b)).collect::<Vec<_>>().join(" "));
            } else {
                log!("loaded maps: +{:?} -{:?} ({} loaded)", added, gone, ids.len());
            }
            self.loaded = ids;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_flags_are_read_from_the_games_flag_blocks() {
        let mut g = crate::testing::FakeGame::new();
        assert!(!event_flag(71001), "no flag manager yet");
        g.set_lit(&[71001, 71007, 1042361951]);
        assert!(event_flag(71001) && event_flag(71007) && event_flag(1042361951));
        assert!(!event_flag(71002) && !event_flag(72001));
        // A grace lit since, another not any more.
        g.set_lit(&[71002]);
        assert!(event_flag(71002) && !event_flag(71001));
    }

    #[test]
    fn the_loaded_maps_are_read_from_the_geometry_manager_in_order() {
        let mut g = crate::testing::FakeGame::new();
        assert!(loaded().is_empty(), "no manager yet");
        let ids = [BlockId::from_parts(60, 42, 36, 0), BlockId::from_parts(10, 0, 0, 0), BlockId::from_parts(60, 41, 36, 0)];
        g.set_loaded(&ids);
        let mut want = ids.to_vec();
        want.sort_by_key(|b| b.0);
        assert_eq!(loaded().iter().map(|b| b.0).collect::<Vec<_>>(), want.iter().map(|b| b.0).collect::<Vec<_>>());
    }

    #[test]
    fn map_names_have_four_two_digit_parts() {
        assert_eq!(name(BlockId::from_parts(60, 42, 36, 0)), "m60_42_36_00");
        assert_eq!(name(BlockId::from_parts(10, 0, 0, 0)), "m10_00_00_00");
        assert_eq!(name(BlockId::from_parts(61, 46, 40, 2)), "m61_46_40_02");
    }

    #[test]
    fn the_two_overworlds() {
        assert!(is_world(60) && is_world(61));
        assert!(!is_world(10) && !is_world(15) && !is_world(255));
    }

    #[test]
    fn dlc_maps_belong_to_the_realm_of_shadow() {
        for a in [20, 21, 25, 28, 40, 43, 61] {
            assert_eq!(world_of(BlockId::from_parts(a, 0, 0, 0)), 61, "m{a}");
        }
        for a in [10, 11, 15, 30, 34, 60] {
            assert_eq!(world_of(BlockId::from_parts(a, 0, 0, 0)), 60, "m{a}");
        }
    }

    #[test]
    fn collision_handles_carry_their_map() {
        let b = BlockId::from_parts(60, 42, 36, 0);
        let hit = ((b.0 as u32 as u64) << 32) | 0x0ff0_0001;
        assert_eq!(hit_block(hit).0, b.0);
    }

    #[test]
    fn collision_handles_read_as_hit_or_hitgeom() {
        let b = BlockId::from_parts(60, 42, 36, 0);
        let hi = (b.0 as u32 as u64) << 32;
        assert_eq!(hit_name(hi | 0x0ff0_0001), "Hit 1 in m60_42_36_00");
        let tile = |area, index| is_near_tile(BlockId::from_parts(area, 42, 36, index));
        assert!(tile(60, 0) && tile(61, 0) && tile(60, 0x10), "up close, the last a variant");
        assert!(!tile(60, 2) && !tile(60, 0x12) && !tile(10, 0), "distant views, a dungeon");
        assert_eq!(hit_name(hi | 0x8ff0_009a), "HitGeom 154 in m60_42_36_00");
        assert_eq!(hit_name(hi | 0x4000_0003), "other 3 in m60_42_36_00");
    }

    #[test]
    fn no_collision_reads_as_none() {
        assert_eq!(hit_name(u64::MAX), "none");
        assert_eq!(hit_block(u64::MAX).area(), 255);
    }

    #[test]
    fn the_loaded_maps_diff_names_what_came_and_went() {
        let a = BlockId::from_parts(60, 42, 36, 0);
        let b = BlockId::from_parts(60, 43, 36, 0);
        let c = BlockId::from_parts(14, 0, 0, 0);
        let (added, gone) = loaded_diff(&[a.0, b.0], &[b, c]);
        assert_eq!(added, vec!["m14_00_00_00"]);
        assert_eq!(gone, vec!["m60_42_36_00"]);
        let (added, gone) = loaded_diff(&[], &[a]);
        assert_eq!((added.len(), gone.len()), (1, 0));
        let (added, gone) = loaded_diff(&[a.0], &[a]);
        assert!(added.is_empty() && gone.is_empty());
    }

    /// WorldMapLegacyConvParam rows: a dungeon point and the same point in
    /// an overworld (grid tile and tile-local position).
    fn conversion(r: &mut eldenring::param::WORLD_MAP_LEGACY_CONV_PARAM_ST, src: (u8, u8, u8), src_pos: Vec3, dst: (u8, u8, u8), dst_pos: Vec3) {
        r.set_src_area_no(src.0);
        r.set_src_grid_x_no(src.1);
        r.set_src_grid_z_no(src.2);
        r.set_src_pos_x(src_pos.x);
        r.set_src_pos_y(src_pos.y);
        r.set_src_pos_z(src_pos.z);
        r.set_dst_area_no(dst.0);
        r.set_dst_grid_x_no(dst.1);
        r.set_dst_grid_z_no(dst.2);
        r.set_dst_pos_x(dst_pos.x);
        r.set_dst_pos_y(dst_pos.y);
        r.set_dst_pos_z(dst_pos.z);
    }

    /// The game's conversions as in 2.7.2.0's first rows for Stormveil and
    /// Belurat, plus rows the mod must pass over.
    fn conversions(g: &mut crate::testing::FakeGame) {
        let rows = g.set_param::<WorldMapLegacyConvParam>(&[100, 101, 102, 103, 104]);
        let mut rows = rows.into_iter();
        // Stormveil: its (5, 0, 2) is overworld tile 40,38's (-11, 70, 30).
        conversion(rows.next().unwrap(), (10, 0, 0), Vec3::new(5.0, 0.0, 2.0), (60, 40, 38), Vec3::new(-11.0, 70.0, 30.0));
        // A second row for Stormveil: the first one wins.
        conversion(rows.next().unwrap(), (10, 0, 0), Vec3::ZERO, (60, 0, 0), Vec3::ZERO);
        // Overworld to overworld (a large tile's): not a dungeon.
        conversion(rows.next().unwrap(), (60, 10, 9), Vec3::ZERO, (60, 40, 38), Vec3::ZERO);
        // Dungeon to dungeon: not tied to an overworld.
        conversion(rows.next().unwrap(), (11, 5, 0), Vec3::ZERO, (19, 0, 0), Vec3::ZERO);
        // Belurat: into the Realm of Shadow.
        conversion(rows.next().unwrap(), (20, 0, 0), Vec3::new(1.0, 2.0, 3.0), (61, 44, 43), Vec3::new(10.0, 20.0, 30.0));
    }

    #[test]
    fn legacy_maps_come_from_the_first_conversion_row_into_an_overworld() {
        let mut g = crate::testing::FakeGame::new();
        assert!(legacy_maps().is_empty(), "no param repository yet");
        conversions(&mut g);
        let maps = legacy_maps();
        let got: Vec<(String, Vec3, u8)> = maps.iter().map(|l| (name(l.block), l.origin, l.world)).collect();
        assert_eq!(
            got,
            vec![
                ("m10_00_00_00".to_string(), Vec3::new(40.0 * 256.0 - 16.0, 70.0, 38.0 * 256.0 + 28.0), 60),
                ("m20_00_00_00".to_string(), Vec3::new(44.0 * 256.0 + 9.0, 18.0, 43.0 * 256.0 + 27.0), 61),
            ]
        );
    }

    #[test]
    fn without_the_games_lists_there_is_no_grace_and_no_warp() {
        let mut g = crate::testing::FakeGame::new();
        let map = BlockId::from_parts(11, 5, 0, 0);
        assert!(lit_grace_near(map, Vec3::ZERO).is_none(), "no param repository yet");
        conversions(&mut g);
        assert!(lit_grace_near(map, Vec3::ZERO).is_none(), "no place in an overworld");
        assert!(!warp(map, 11051950), "no GameMan yet");
        let gm = g.singleton::<eldenring::cs::GameMan>();
        assert!(warp(map, 11051950));
        assert!(gm.warp_requested && gm.move_map_target == map && gm.initial_area_entity_id == 11051950);
    }

    /// A BonfireWarpParam row.
    fn grace(r: &mut eldenring::param::BONFIRE_WARP_PARAM_ST, map: (u8, u8, u8), pos: Vec3, flag: u32) {
        r.set_area_no(map.0);
        r.set_grid_x_no(map.1);
        r.set_grid_z_no(map.2);
        r.set_pos_x(pos.x);
        r.set_pos_y(pos.y);
        r.set_pos_z(pos.z);
        r.set_eventflag_id(flag);
    }

    fn graces(g: &mut crate::testing::FakeGame) {
        let mut rows = g.set_param::<BonfireWarpParam>(&[0, 100000, 100001, 100002, 140000, 61423601, 61423602]).into_iter();
        grace(rows.next().unwrap(), (10, 0, 0), Vec3::ONE, 71000); // row 0: a placeholder
        grace(rows.next().unwrap(), (10, 0, 0), Vec3::new(1.0, 2.0, 3.0), 71001);
        grace(rows.next().unwrap(), (10, 0, 0), Vec3::ZERO, 0); // no flag: never lit
        grace(rows.next().unwrap(), (10, 0, 0), Vec3::new(-4.0, 0.0, 8.0), 71002);
        grace(rows.next().unwrap(), (14, 0, 0), Vec3::ZERO, 71400); // no conversion for m14 here
        grace(rows.next().unwrap(), (60, 42, 36), Vec3::new(10.0, 5.0, -20.0), 76101);
        grace(rows.next().unwrap(), (61, 46, 40), Vec3::new(0.0, 341.0, 0.0), 0);
    }

    #[test]
    fn legacy_graces_are_the_dungeon_graces_with_flags_at_overworld_positions() {
        let mut g = crate::testing::FakeGame::new();
        assert!(legacy_graces().is_empty() && overworld_graces().is_empty(), "no param repository yet");
        conversions(&mut g);
        graces(&mut g);
        let origin = legacy_maps()[0].origin;
        let got: Vec<(String, Vec3, u32)> = legacy_graces().iter().map(|l| (name(l.map), l.pos, l.flag)).collect();
        assert_eq!(
            got,
            vec![
                ("m10_00_00_00".to_string(), origin + Vec3::new(1.0, 2.0, 3.0), 71001),
                ("m10_00_00_00".to_string(), origin + Vec3::new(-4.0, 0.0, 8.0), 71002),
            ]
        );
    }

    #[test]
    fn overworld_graces_are_at_their_tiles_global_positions() {
        let mut g = crate::testing::FakeGame::new();
        graces(&mut g);
        let got: Vec<(String, Vec3, u32)> = overworld_graces().iter().map(|l| (name(l.map), l.pos, l.flag)).collect();
        assert_eq!(got, vec![("m60_42_36_00".to_string(), Vec3::new(42.0 * 256.0 + 10.0, 5.0, 36.0 * 256.0 - 20.0), 76101)]);
    }

    #[test]
    fn the_nearest_lit_grace_is_one_of_the_launchs_dungeon_or_overworld() {
        let mut g = crate::testing::FakeGame::new();
        conversions(&mut g);
        let mut rows = g.set_param::<BonfireWarpParam>(&[0, 100001, 100002, 100003, 61423601, 61433601, 69464001]).into_iter();
        let mut row = |map, pos, flag: u32| {
            let r = rows.next().unwrap();
            grace(r, map, pos, flag);
            r.set_bonfire_entity_id(flag * 10);
        };
        row((10, 0, 0), Vec3::ONE, 1); // row 0: a placeholder
        row((10, 0, 0), Vec3::ZERO, 2);
        row((10, 0, 0), Vec3::X * 50.0, 3);
        row((10, 0, 0), Vec3::X * 40.0, 4); // not lit
        row((60, 42, 36), Vec3::X * 10.0, 5);
        row((60, 43, 36), Vec3::X * 10.0, 6);
        row((61, 42, 36), Vec3::X * 60.0, 7);
        g.set_lit(&[1, 2, 3, 5, 6, 7]);
        let origin = legacy_maps()[0].origin;
        let near = |home: (u8, u8, u8), at: Vec3| {
            lit_grace_near(BlockId::from_parts(home.0, home.1, home.2, 0), at).map(|(map, pos, entity)| (name(map), pos, entity))
        };
        assert_eq!(near((10, 0, 0), origin + Vec3::X * 41.0), Some(("m10_00_00_00".into(), origin + Vec3::X * 50.0, 30)));
        // An overworld's, on whichever tile, and not the other overworld's.
        let tile = |x: f32| Vec3::new(x * 256.0, 0.0, 36.0 * 256.0);
        assert_eq!(near((60, 42, 36), tile(42.0) + Vec3::X * 60.0), Some(("m60_42_36_00".into(), tile(42.0) + Vec3::X * 10.0, 50)));
        assert_eq!(near((60, 42, 36), tile(42.0) + Vec3::X * 200.0), Some(("m60_43_36_00".into(), tile(43.0) + Vec3::X * 10.0, 60)));
        assert_eq!(near((61, 45, 40), tile(42.0)), Some(("m61_42_36_00".into(), tile(42.0) + Vec3::X * 60.0, 70)));
        assert_eq!(near((20, 0, 0), Vec3::ZERO), None, "none lit there");
    }

    #[test]
    fn water_and_lava_are_told_by_their_on_hit_effect_and_floor() {
        use crate::water::Liquid;
        use eldenring::cs::HitMtrlParam;
        let mut g = crate::testing::FakeGame::new();
        assert!(liquid_materials().is_empty(), "no param repository yet");
        let mut rows = g.set_param::<HitMtrlParam>(&[0, 7, 20, 21, 23, 44, 62]).into_iter();
        let _ground = rows.next().unwrap();
        let lava = rows.next().unwrap();
        lava.set_foot_effect_height_type(2);
        lava.set_floor_height_type(1);
        let wet0 = rows.next().unwrap();
        wet0.set_sp_effect_id_on_hit0(4190);
        let wet1 = rows.next().unwrap();
        wet1.set_sp_effect_id_on_hit1(4190);
        wet1.set_foot_effect_height_type(1);
        let _row23 = rows.next().unwrap(); // water by its id
        let high_foot = rows.next().unwrap(); // foot effect 2 on an ordinary floor
        high_foot.set_foot_effect_height_type(2);
        let lava2 = rows.next().unwrap();
        lava2.set_foot_effect_height_type(2);
        lava2.set_floor_height_type(1);
        lava2.set_sp_effect_id_on_hit0(4101);
        let got = liquid_materials();
        let want = vec![(7, Liquid::Lava), (20, Liquid::Water(0.15)), (21, Liquid::Water(0.35)), (23, Liquid::Water(0.15)), (62, Liquid::Lava)];
        assert_eq!(got.len(), want.len(), "{got:?}");
        for ((id, l), (wid, wl)) in got.iter().zip(&want) {
            let same = match (l, wl) {
                (Liquid::Water(a), Liquid::Water(b)) => (a - b).abs() < 1e-6,
                (a, b) => a == b,
            };
            assert!(id == wid && same, "{id}: {l:?} is not {wid}: {wl:?}");
        }
    }

    #[test]
    fn the_watch_logs_the_maps_block_and_region_when_they_change() {
        let _l = crate::testing::globals();
        let mut g = crate::testing::FakeGame::in_game(Vec3::ZERO, 100);
        conversions(&mut g);
        let a = BlockId::from_parts(60, 42, 36, 0);
        let b = BlockId::from_parts(60, 43, 36, 0);
        g.set_loaded(&[a]);
        let fa = g.singleton::<FieldArea>();
        fa.map_place_name_id = 6100;
        let pl = crate::game::main_player().unwrap();
        pl.current_block_id = a;
        let mut w = Watch::default();
        crate::log::take_lines();
        w.tick(pl, false);
        let first = crate::log::take_lines().join("\n");
        assert!(first.contains("legacy map m10_00_00_00 has its origin at overworld"), "{first}");
        assert!(first.contains("player's block: m60_42_36_00"), "{first}");
        assert!(first.contains("region: place name 6100"), "{first}");
        assert!(first.contains("loaded maps: m60_42_36_00"), "{first}");
        // Within half a second: nothing, whatever changed.
        g.set_loaded(&[a, b]);
        w.tick(pl, false);
        assert!(crate::log::take_lines().is_empty());
        // Later: what changed, and only that; the block not while flying.
        w.next = 0.0;
        pl.current_block_id = b;
        w.tick(pl, true);
        let next = crate::log::take_lines().join("\n");
        assert!(next.contains("loaded maps: +[\"m60_43_36_00\"] -[] (2 loaded)"), "{next}");
        assert!(!next.contains("player's block") && !next.contains("region:") && !next.contains("legacy map"), "{next}");
        w.next = 0.0;
        fa.map_place_name_id = 6101;
        w.tick(pl, false);
        let last = crate::log::take_lines().join("\n");
        assert!(last.contains("player's block: m60_43_36_00") && last.contains("region: place name 6101"), "{last}");
    }
}
