use crate::object::{OSMObject, OSMObjectSpecifics, OSMObjectType};
use crate::overpass_api::Servers;
use crate::raw_object::{OSMObject as RawOSMObject, OSMObjectOrRemark};
use crate::utils;
use crate::BoundaryRect;
use crate::{Error, Result};
use chrono::{DateTime, TimeZone, Utc};
use geo_types::{Geometry, GeometryCollection, LineString, Point, Polygon};
use hashbrown::HashMap;
use itertools::Itertools;
use log::{debug, info, trace, warn};
use once_cell::sync::Lazy;
use quick_xml::de::Deserializer;
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition, WriteTransaction};
use serde::Deserialize;

const OBJECTS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("osm_objects");
use smol_str::{format_smolstr, SmolStr};
use std::cell::{Ref, RefCell};
use std::cmp;
use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use wkb::writer as wkb_writer;
use zstd_util::ZstdContext;

pub const ANY_TIME: Option<&DateTime<Utc>> = None;

const COMPRESSION_LEVEL: i32 = 10;

static ZSTD_CONTEXT: Lazy<Mutex<ZstdContext>> = Lazy::new(|| {
    let dict = fs::read("fts.dict").expect("Could not read ZSTD dictionary.");
    Mutex::new(ZstdContext::new(COMPRESSION_LEVEL, Some(&dict)))
});

type ObjectInArea = (SmolStr, Vec<u8>);

fn serialize_and_compress(object: &OSMObject) -> Result<Vec<u8>> {
    let serialized = bitcode::serialize(object)?;
    Ok(ZSTD_CONTEXT.lock().unwrap().compress(&serialized)?)
}

pub fn open_cache(past_time: Option<&DateTime<impl TimeZone>>) -> Result<Database> {
    let cache_path = if let Some(time) = past_time {
        format!(
            "entities_cache_{}.redb",
            time.with_timezone(&Utc).timestamp()
        )
    } else {
        "entities_cache.redb".to_string()
    };
    let db = Database::create(&cache_path)?;
    let txn = db.begin_write()?;
    txn.open_table(OBJECTS_TABLE)?;
    txn.commit()?;
    Ok(db)
}

fn deserialize_compressed(compressed: &[u8]) -> Result<OSMObject> {
    let serialized = ZSTD_CONTEXT.lock().unwrap().decompress(compressed)?;
    Ok(bitcode::deserialize(&serialized)?)
}

fn translate_type_shortcut(shortcut: char) -> &'static str {
    match shortcut {
        'n' => "node",
        'w' => "way",
        'r' => "relation",
        _ => unreachable!(),
    }
}

fn format_query(past_time: &Option<String>, timeout: u32, maxsize: usize, query: &str) -> String {
    let date_specifier = if let Some(timespec) = past_time {
        format!("[date:\"{timespec}\"]")
    } else {
        "".to_string()
    };
    format!(
        "{}[timeout:{timeout}][maxsize:{maxsize}];{query};out meta;",
        date_specifier
    )
}

fn format_data_retrieval(area: i64) -> String {
    format!(r#"((area({area});node(area);area({area});way(area);area({area});rel(area);>>;);>>;)"#)
}

pub struct OSMObjectManager {
    geometries_cache: RefCell<HashMap<ObjectInArea, Option<Geometry<f64>>>>,
    api_servers: Arc<Servers>,
    cache: Arc<Database>,
    retrieved_from_network: RefCell<HashSet<SmolStr>>,
    cache_queries: RefCell<u32>,
    cache_hits: RefCell<u32>,
    past_time: Option<String>,
}
impl OSMObjectManager {
    /// Use this constructor only if there's only one OSMObjectManager at a time.
    pub fn new(past_time: Option<&DateTime<impl TimeZone>>) -> Result<Self> {
        Self::new_multithread(
            past_time,
            Arc::new(Servers::default()),
            Arc::new(open_cache(past_time)?),
        )
    }

    /// Creates an OsmObjectManager in a scenario where each thread has its own instance and there are at least two of these.
    pub fn new_multithread(
        past_time: Option<&DateTime<impl TimeZone>>,
        servers: Arc<Servers>,
        cache: Arc<Database>,
    ) -> Result<Self> {
        Ok(OSMObjectManager {
            api_servers: servers,
            cache,
            geometries_cache: RefCell::new(HashMap::new()),
            retrieved_from_network: RefCell::new(HashSet::new()),
            cache_queries: RefCell::new(0),
            cache_hits: RefCell::new(0),
            past_time: past_time.map(|t| t.with_timezone(&Utc).to_rfc3339()),
        })
    }

    pub fn get_ids_retrieved_from_network(&self) -> Ref<'_, HashSet<SmolStr>> {
        self.retrieved_from_network.borrow()
    }

pub fn cache_object(&self, object: &OSMObject) -> Result<()> {
        let wtxn = self.cache.begin_write()?;
        self.cache_object_internal(object, &wtxn)?;
        wtxn.commit()?;
        Ok(())
    }

    fn cache_object_internal(&self, object: &OSMObject, wtxn: &WriteTransaction) -> Result<()> {
        let compressed = serialize_and_compress(object)?;
        {
            let mut table = wtxn.open_table(OBJECTS_TABLE)?;
            table.insert(object.unique_id().as_str(), compressed.as_slice())?;
        }
        Ok(())
    }

    fn has_object(&self, id: &str) -> Result<bool> {
        *self.cache_queries.borrow_mut() += 1;
        let txn = self.cache.begin_read()?;
        let table = txn.open_table(OBJECTS_TABLE)?;
        let exists = table.get(id)?.is_some();
        if exists {
            *self.cache_hits.borrow_mut() += 1;
        }
        Ok(exists)
    }

    fn get_cached_object(&self, id: &str) -> Result<Option<OSMObject>> {
        let txn = self.cache.begin_read()?;
        let table = txn.open_table(OBJECTS_TABLE)?;
        if let Some(data) = table.get_owned(id)? {
            Ok(Some(deserialize_compressed(data.value())?))
        } else {
            Ok(None)
        }
    }

    fn run_query(&self, query: &str, result_to_tempfile: bool) -> Result<Box<dyn Read + Send>> {
        self.api_servers.run_query(query, result_to_tempfile)
    }

    fn cache_objects_from(
        &self,
        readable: Box<dyn Read>,
        return_objects: bool,
    ) -> Result<Vec<OSMObject>> {
        let start = Instant::now();
        let mut objects = Vec::new();
        let mut cached_readable = BufReader::with_capacity(65536, readable);
        let mut line = String::new();
        // Read past the xml declaration, the initial osm tag, and the note and meta tags.
        // Fortunately, every of these has a line of its own.
        for _ in 0..4 {
            cached_readable.read_line(&mut line)?;
        }
        let mut de = Deserializer::from_reader(cached_readable);
        let wtxn = self.cache.begin_write()?;
        while let Ok(obj) = OSMObjectOrRemark::deserialize(&mut de) {
            let raw: RawOSMObject = obj.try_into()?;
            let internal_object: OSMObject = raw.try_into()?;
            self.retrieved_from_network
                .borrow_mut()
                .insert(internal_object.unique_id());
            self.cache_object_internal(&internal_object, &wtxn)?;
            if return_objects {
                objects.push(internal_object);
            }
        }
        wtxn.commit()?;
        debug!("Caching finished after {:?}", start.elapsed());
        Ok(objects)
    }

    pub fn lookup_objects_in(&self, area: i64) -> Result<()> {
        info!("Looking up all objects in area {}.", area);
        // Area retrieval queries are costly, so tell the server about it upfront.
        let query = format_query(
            &self.past_time,
            900,
            1073741824,
            &format_data_retrieval(area),
        );
        let readable = self.run_query(&query, true)?;
        self.cache_objects_from(readable, false)?;
        // Ensure that we have the object for the area as well, it sometimes might not be returned by the previous query.
        self.lookup_objects(&mut [crate::area_id_to_osm_id(area)])?;
        Ok(())
    }

    fn lookup_objects<S: AsRef<str>>(&self, ids: &mut [S]) -> Result<()> {
        if self.past_time.is_none() {
            // No historical date: use the OSM REST API, which avoids Overpass rate limits.
            let smol_ids: Vec<smol_str::SmolStr> =
                ids.iter().map(|s| smol_str::SmolStr::new(s.as_ref())).collect();
            let mut smol_ids = smol_ids;
            let objects = crate::osm_rest_api::fetch_objects_by_ids(&mut smol_ids)?;
            let wtxn = self.cache.begin_write()?;
            for obj in &objects {
                self.retrieved_from_network
                    .borrow_mut()
                    .insert(obj.unique_id());
                self.cache_object_internal(obj, &wtxn)?;
            }
            wtxn.commit()?;
            self.ensure_has_cached_dependencies_for(&objects)?;
            return Ok(());
        }

        // Historical query: must use Overpass (OSM REST API has no time-travel support).
        fn batch_size_for_object_type(object_type: char) -> usize {
            match object_type {
                'n' => 4512,
                'w' => 2024,
                'r' => 560,
                val => {
                    panic!("Unsupported object type {val}.");
                }
            }
        }
        fn memory_cost_per_instance(object_type: char) -> usize {
            1073741824 / batch_size_for_object_type(object_type)
        }
        let mut objects: Vec<OSMObject> = Vec::with_capacity(ids.len());
        ids.sort_unstable_by_key(|oid| oid.as_ref().chars().next());
        for (entity_type, entity_ids) in &ids
            .iter()
            .chunk_by(|oid| oid.as_ref().chars().next().unwrap())
        {
            for chunk in &entity_ids.chunks(batch_size_for_object_type(entity_type)) {
                let ids_str = chunk.map(|c| &(c.as_ref())[1..]).join(",");
                // Note that this way of counting the actual chunk length is inefficient, so if anyone knows of a better way, i am open ears.
                let query = format_query(
                    &self.past_time,
                    900,
                    memory_cost_per_instance(entity_type) * (ids_str.matches(',').count() + 1),
                    &format!("{}(id:{})", translate_type_shortcut(entity_type), ids_str),
                );
                let readable = self.run_query(&query, false)?;
                objects.extend(self.cache_objects_from(readable, true)?);
            }
        }
        self.ensure_has_cached_dependencies_for(&objects)?;
        Ok(())
    }

    pub fn ensure_has_cached_dependencies_for<O: AsRef<OSMObject>>(
        &self,
        objects: &[O],
    ) -> Result<()> {
        use self::OSMObjectSpecifics::*;
        let mut missing = vec![];
        let mut total_examined = 0;
        for object in objects {
            match object.as_ref().specifics {
                Node { .. } => continue, // Nodes have no dependencies
                Way { ref nodes, .. } => {
                    for node in nodes {
                        total_examined += 1;
                        let node_id = format_smolstr!("n{node}");
                        if !self.has_object(&node_id)? {
                            debug!("Node with id {} missing.", node_id);
                            missing.push(node_id);
                        }
                    }
                }
                Relation { ref members, .. } => {
                    for member in members {
                        total_examined += 1;
                        if !self.has_object(&member.unique_reference())? {
                            debug!("Object {} is missing.", member.unique_reference());
                            missing.push(member.unique_reference());
                        }
                    }
                }
            }
        }
        if !missing.is_empty() {
            debug!(
                "Out of {} objects {} was missing.",
                total_examined,
                missing.len()
            );
            self.lookup_objects(&mut missing[..])?;
        }
        Ok(())
    }

    fn related_objects_of<'a>(
        &'a self,
        object: &'a OSMObject,
    ) -> Result<impl Iterator<Item = OSMObject> + 'a> {
        self.ensure_has_cached_dependencies_for(&[object])?;
        Ok(object.related_ids().filter_map(move |(id, maybe_role)| {
            let obj = self.get_cached_object(&id);
            match obj {
                Ok(Some(o)) => Some((o, maybe_role)),
                _ => {
                    warn!("The OSM object {} references non-existent object {}, ignoring that particular reference.", object.unique_id(), id);
                    None
            }
        }
            }).map(move |(mut related, maybe_role)| {
                OSMObjectManager::enrich_tags(object, &mut related);
            if let Some(role) = maybe_role {
                related.tags.insert("role".to_string(), role.to_string());
            }
            related
        }))
    }

    pub fn get_object(&self, id: &str) -> Result<Option<OSMObject>> {
        if !self.has_object(id)? {
            self.lookup_objects(&mut [id])?;
        }
        self.get_cached_object(id)
    }

    fn enrich_tags(parent: &OSMObject, child: &mut OSMObject) {
        child
            .tags
            .insert("parent_id".to_string(), parent.unique_id().to_string());
    }

    fn get_way_coords(
        &self,
        way: &OSMObject,
        object_bounds: &BoundaryRect,
    ) -> Result<LineString<f64>> {
        use self::OSMObjectSpecifics::{Node, Way};
        let node_count = match &way.specifics {
            Way { nodes } => nodes.len(),
            _ => {
                warn!("Requested to get a coord sequence for {}.", way.unique_id());
                return Err(Error::NotAWay);
            }
        };
        let mut coords = Vec::with_capacity(node_count);
        for obj in self.related_objects_of(way)? {
            match obj.specifics {
                Node { lon, lat } if object_bounds.contains_point(lon, lat) => {
                    coords.push((lon, lat));
                }
                _ => {}
            }
        }
        Ok(coords.into())
    }

    pub fn get_geometry_as_wkb(
        &self,
        object: &OSMObject,
        object_bounds: &BoundaryRect,
    ) -> Result<Option<Vec<u8>>> {
        match self.get_geometry_of(object, object_bounds)? {
            None => Ok(None),
            Some(geom) => {
                let mut wkb_data = Vec::new();
                wkb_writer::write_geometry(
                    &mut wkb_data,
                    &geom,
                    &wkb_writer::WriteOptions::default(),
                )
                .map_err(|e| Error::WKBWriteError(format!("{e:?}")))?;
                Ok(Some(wkb_data))
            }
        }
    }

    pub fn get_geometry_of(
        &self,
        object: &OSMObject,
        object_bounds: &BoundaryRect,
    ) -> Result<Option<Geometry<f64>>> {
        self.get_geometry_of_internal(object, object_bounds, &mut HashSet::new())
    }

    fn get_geometry_of_internal(
        &self,
        object: &OSMObject,
        object_bounds: &BoundaryRect,
        seen_ids: &mut HashSet<SmolStr>,
    ) -> Result<Option<Geometry<f64>>> {
        let uid = object.unique_id();
        let key = (uid, object_bounds.to_hashable_key());
        let maybe_geom = self.geometries_cache.borrow().get(&key).cloned();
        let res = match maybe_geom {
            Some(g) => g,
            None => {
                let geom = self.get_geometry_of_uncached(object, object_bounds, seen_ids)?;
                trace!(
                    "Object {} has in bounds {:?} geometry {:?}",
                    object.unique_id(),
                    object_bounds,
                    geom
                );
                self.geometries_cache.borrow_mut().insert(key, geom.clone());
                geom
            }
        };
        Ok(res)
    }

    fn get_geometry_of_uncached(
        &self,
        object: &OSMObject,
        object_bounds: &BoundaryRect,
        seen_ids: &mut HashSet<SmolStr>,
    ) -> Result<Option<Geometry<f64>>> {
        trace!(
            "No cached geometry for {}, creating it.",
            object.unique_id()
        );
        use self::OSMObjectSpecifics::*;
        match object.specifics {
            Node { lon, lat } if object_bounds.contains_point(lon, lat) => {
                Ok(Some(Point::new(lon, lat).into()))
            }
            Way { .. } => {
                let coords = self.get_way_coords(object, object_bounds)?;
                if coords.0.is_empty() {
                    debug!(
                        "Zero nodes for object {}, likely filtere by the object boundary",
                        object.unique_id()
                    );
                    return Ok(None);
                }
                if coords.0.len() == 1 {
                    return Ok(Some(Point::new(coords.0[0].x, coords.0[0].y).into()));
                }
                if utils::object_should_have_closed_geometry(object) && coords.0.len() > 2 {
                    Ok(Some(Polygon::new(coords, vec![]).into()))
                } else {
                    Ok(Some(coords.into()))
                }
            }
            Relation { .. } => {
                let should_be_multipolygon =
                    object.tags.get("type").map(|t| t.as_str()).unwrap_or("") == "multipolygon";
                let mut inners = vec![];
                let mut outers = vec![];
                let mut others = vec![];
                for related in self.related_objects_of(object)? {
                    let role = related.tags.get("role").map(|r| r.as_str()).unwrap_or("");
                    match role {
                        "inner" => self.extend_list_of_polygon_parts(&mut inners, related)?,
                        "outer" => self.extend_list_of_polygon_parts(&mut outers, related)?,
                        _ => others.push(related),
                    }
                }
                inners.dedup();
                outers.dedup();
                let mut multipolygon = None;
                if should_be_multipolygon {
                    if (!outers.is_empty() || !inners.is_empty()) && !others.is_empty() {
                        warn!("Could not create multipolygon from object {}, it has {} inner ring(s), {} outer ring(s) and {} other part(s).", object.unique_id(), inners.len(), outers.len(), others.len());
                    } else if outers.is_empty() {
                        // Likely a multipolygon from a list of outer ring specifications without an explicit role.
                        multipolygon = self.construct_multipolygon_from_parts(
                            object.unique_id(),
                            inners.as_slice(),
                            others.as_slice(),
                            object_bounds,
                            seen_ids,
                        )?;
                    } else {
                        multipolygon = self.construct_multipolygon_from_parts(
                            object.unique_id(),
                            inners.as_slice(),
                            outers.as_slice(),
                            object_bounds,
                            seen_ids,
                        )?;
                    }
                }
                if multipolygon.is_some() {
                    Ok(multipolygon)
                } else if !outers.is_empty() && !should_be_multipolygon {
                    // Try to create a multipolygon from whatewer we have roles for and add it to the rest, if there's any rest.
                    match self.construct_multipolygon_from_parts(
                        object.unique_id(),
                        inners.as_slice(),
                        outers.as_slice(),
                        object_bounds,
                        seen_ids,
                    )? {
                        Some(poly) if others.is_empty() => Ok(Some(poly)),
                        Some(poly) => {
                            let mut coll = GeometryCollection::default();
                            coll.0.push(poly);
                            for o in others {
                                if let Some(o) =
                                    self.get_geometry_of_internal(&o, object_bounds, seen_ids)?
                                {
                                    coll.0.push(o);
                                }
                            }
                            Ok(Some(utils::unnest_geometry(Geometry::GeometryCollection(
                                coll,
                            ))))
                        }
                        None => self.create_geometry_collection(object, object_bounds, seen_ids),
                    }
                } else {
                    self.create_geometry_collection(object, object_bounds, seen_ids)
                }
            }
            _ => Ok(None),
        }
    }

    fn extend_list_of_polygon_parts(
        &self,
        parts: &mut Vec<OSMObject>,
        new_object: OSMObject,
    ) -> Result<()> {
        match new_object.object_type() {
            OSMObjectType::Node => {
                warn!(
                    "A node {} can not be a direct part of a polygon defining relationship.",
                    new_object.unique_id()
                );
            }
            OSMObjectType::Way => {
                parts.push(new_object);
            }
            OSMObjectType::Relation => {
                parts.extend(
                    self.related_objects_of(&new_object)?
                        .filter(|o| o.object_type() == OSMObjectType::Way),
                );
            }
        }
        Ok(())
    }

    fn create_geometry_collection(
        &self,
        object: &OSMObject,
        object_bounds: &BoundaryRect,
        seen_ids: &mut HashSet<SmolStr>,
    ) -> Result<Option<Geometry<f64>>> {
        let mut coll = GeometryCollection::default();
        for related in self.related_objects_of(object)? {
            let related_id = related.unique_id();
            if related_id.starts_with('r') {
                // We track only relations, because nothing else can form a complete cycl{ //e
                if seen_ids.contains(&related_id) {
                    warn!("While crreating a geometry collection for {}, found a reference cycle involving {}.", object.unique_id(), related_id);
                    continue;
                } else {
                    seen_ids.insert(related_id);
                }
            }
            let related_geom = self.get_geometry_of_internal(&related, object_bounds, seen_ids)?;
            if let Some(related_geom) = related_geom {
                coll.0.push(related_geom);
            }
        }
        if coll.is_empty() {
            Ok(None)
        } else {
            Ok(Some(utils::unnest_geometry(Geometry::GeometryCollection(
                coll,
            ))))
        }
    }

    fn construct_multipolygon_from_parts(
        &self,
        object_id: SmolStr,
        inner_objects: &[OSMObject],
        outer_objects: &[OSMObject],
        object_bounds: &BoundaryRect,
        seen_ids: &mut HashSet<SmolStr>,
    ) -> Result<Option<Geometry<f64>>> {
        let mut inners = vec![];
        let mut outers = vec![];
        for i in inner_objects {
            if i.object_type() != OSMObjectType::Way {
                warn!(
                    "Inner ring {} of object {} is not a way, ignoring it.",
                    i.unique_id(),
                    object_id
                );
                continue;
            }
            if seen_ids.contains(&i.unique_id()) {
                warn!(
                    "While crreating a multipolygon for {}, found a reference cycle involving {}.",
                    object_id,
                    i.unique_id()
                );
                continue;
            } else {
                seen_ids.insert(i.unique_id());
            }
            let coords = self.get_way_coords(i, object_bounds)?;
            if !coords.0.is_empty() {
                inners.push(coords);
            }
        }
        for o in outer_objects {
            if o.object_type() != OSMObjectType::Way {
                warn!(
                    "Outer ring {} of object {} is not a way, ignoring it.",
                    o.unique_id(),
                    object_id
                );
                continue;
            }
            if seen_ids.contains(&o.unique_id()) {
                warn!(
                    "While crreating a multipolygon for {}, found a reference cycle involving {}.",
                    object_id,
                    o.unique_id()
                );
                continue;
            } else {
                seen_ids.insert(o.unique_id());
            }
            let coords = self.get_way_coords(o, object_bounds)?;
            if !coords.0.is_empty() {
                outers.push(coords);
            }
        }
        utils::connect_polygon_segments(&mut inners);
        utils::connect_polygon_segments(&mut outers);
        if outers.len() != 1 && !inners.is_empty() {
            warn!("multiple outer ring(s) and some inner ring(s), geometry for object {object_id} is ambiguous.");
            return Ok(None);
        }
        let mut polys = Vec::with_capacity(cmp::max(inners.len(), outers.len()));
        if inners.is_empty() {
            // A possible multipolygon given a list of outer rings.
            // The number of needed points, e. g. 4 or more, is because the polygon closing logic closes the polygon, which adds a point, so we need at-least 3 original ones.
            for outer in outers {
                if outer.0.len() < 4 {
                    warn!("One of the outer rings of object {object_id} did not have enough points, falling back to a geometry collection.");
                    return Ok(None);
                }
                polys.push(Polygon::new(outer, vec![]));
            }
        } else {
            // A single polygon given an outer ring and list of inner hole rings.
            // The magic number of points has the same reason as above.
            for inner in &inners {
                if inner.0.len() < 4 {
                    warn!("One of the inner polygons for object {object_id} did not have enough points, falling back to a geometry collection.");
                    return Ok(None);
                }
            }
            polys.push(Polygon::new(outers[0].clone(), inners.clone()))
        }
        if polys.len() == 1 {
            Ok(Some(polys[0].clone().into()))
        } else if polys.is_empty() {
            Ok(None)
        } else {
            Ok(Some(Geometry::GeometryCollection(polys.into())))
        }
    }

    pub fn get_area_parents(&self, area_id: i64) -> Result<Vec<OSMObject>> {
        // We're intentionally ignoring the past time, as this query times out with any past time value, and these areas will most likely be valid in our timeframes.
        let query = format_query(
            &None,
            900,
            500_000_000,
            &format!("rel({});<<", area_id - 3_600_000_000),
        );
        let readable = self.run_query(&query, false)?;
        self.cache_objects_from(readable, true)
    }

    pub fn cached_objects(&self) -> Result<Box<dyn Iterator<Item = OSMObject>>> {
        let txn = self.cache.begin_read()?;
        let table = txn.open_table(OBJECTS_TABLE)?;
        let mut objects = vec![];
        for result in table.iter()? {
            let (_, v) = result?;
            objects.push(deserialize_compressed(v.value())?);
        }
        Ok(Box::new(objects.into_iter()))
    }

    pub fn remove_cached_object(&self, id: &str) -> Result<()> {
        let txn = self.cache.begin_write()?;
        {
            let mut table = txn.open_table(OBJECTS_TABLE)?;
            table.remove(id)?;
        }
        txn.commit()?;
        Ok(())
    }
}

impl Drop for OSMObjectManager {
    fn drop(&mut self) {
        info!(
            "Out of {} entity cache queries {} were cache hits.",
            self.cache_queries.borrow(),
            self.cache_hits.borrow()
        );
    }
}
