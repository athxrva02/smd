//! Versioned content-addressed source objects. See docs/source-objects.md.
use super::{Chunk, Kind, Node, Piece, SourceBuffer};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt,
    sync::Arc,
};

pub type ObjectId = [u8; 32];
const MAGIC: &[u8; 7] = b"SMDOBJ\0";
const VERSION: u16 = 1;
const HEADER: usize = 18;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    pub kind: u8,
    pub version: u16,
    pub payload: Vec<u8>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectError {
    Malformed,
    UnsupportedVersion,
    HashMismatch,
    MissingObject,
    WrongKind,
    LimitExceeded,
    InvalidSource,
    InvalidTree,
    Collision,
}
impl fmt::Display for ObjectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "source object error: {self:?}")
    }
}
impl std::error::Error for ObjectError {}

#[derive(Debug, Clone, Copy)]
pub struct DecodeLimits {
    pub max_objects: usize,
    pub max_total_payload: usize,
    pub max_source_bytes: usize,
    pub max_depth: usize,
    pub max_chunk_bytes: usize,
}
impl Default for DecodeLimits {
    fn default() -> Self {
        Self {
            max_objects: 100_000,
            max_total_payload: 128 * 1024 * 1024,
            max_source_bytes: 100 * 1024 * 1024,
            max_depth: 64,
            max_chunk_bytes: 64 * 1024,
        }
    }
}

fn hash(kind: u8, version: u16, payload: &[u8]) -> ObjectId {
    super::diagnostics::hashed_payload(payload.len());
    let mut hash = Sha256::new();
    hash.update(MAGIC);
    hash.update([kind]);
    hash.update(version.to_le_bytes());
    hash.update((payload.len() as u64).to_le_bytes());
    hash.update(payload);
    hash.finalize().into()
}
fn leaf_payload(chunk: ObjectId, fields: [usize; 5]) -> [u8; 72] {
    let mut output = [0; 72];
    output[..32].copy_from_slice(&chunk);
    for (i, value) in fields.into_iter().enumerate() {
        output[32 + i * 8..40 + i * 8].copy_from_slice(&(value as u64).to_le_bytes());
    }
    output
}
fn branch_payload(left: ObjectId, right: ObjectId, fields: [usize; 5]) -> [u8; 104] {
    let mut output = [0; 104];
    output[..32].copy_from_slice(&left);
    output[32..64].copy_from_slice(&right);
    for (i, value) in fields.into_iter().enumerate() {
        output[64 + i * 8..72 + i * 8].copy_from_slice(&(value as u64).to_le_bytes());
    }
    output
}
pub(crate) fn hash_empty() -> ObjectId {
    hash(0, VERSION, &[])
}
pub(crate) fn hash_chunk(text: &str) -> ObjectId {
    hash(1, VERSION, text.as_bytes())
}
pub(crate) fn hash_leaf(
    chunk: ObjectId,
    start: usize,
    end: usize,
    bytes: usize,
    breaks: usize,
    trailing: usize,
) -> ObjectId {
    hash(
        2,
        VERSION,
        &leaf_payload(chunk, [start, end, bytes, breaks, trailing]),
    )
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn hash_branch(
    left: ObjectId,
    right: ObjectId,
    bytes: usize,
    breaks: usize,
    trailing: usize,
    pieces: usize,
    height: usize,
) -> ObjectId {
    hash(
        3,
        VERSION,
        &branch_payload(left, right, [bytes, breaks, trailing, pieces, height]),
    )
}
impl Object {
    pub fn id(&self) -> ObjectId {
        hash(self.kind, self.version, &self.payload)
    }
    pub fn encode(&self) -> Vec<u8> {
        super::diagnostics::copied(HEADER + self.payload.len());
        let mut output = Vec::with_capacity(HEADER + self.payload.len());
        output.extend_from_slice(MAGIC);
        output.push(self.kind);
        output.extend_from_slice(&self.version.to_le_bytes());
        output.extend_from_slice(&(self.payload.len() as u64).to_le_bytes());
        output.extend_from_slice(&self.payload);
        output
    }
    /// Validate header and length limits before copying any payload.
    pub fn decode(encoded: &[u8], limits: DecodeLimits) -> Result<Self, ObjectError> {
        if encoded.len() < HEADER || &encoded[..7] != MAGIC {
            return Err(ObjectError::Malformed);
        }
        let version = u16::from_le_bytes(encoded[8..10].try_into().unwrap());
        let size = usize::try_from(u64::from_le_bytes(encoded[10..18].try_into().unwrap()))
            .map_err(|_| ObjectError::LimitExceeded)?;
        let kind = encoded[7];
        validate_header(kind, version, size, limits)?;
        if size.checked_add(HEADER) != Some(encoded.len()) {
            return Err(ObjectError::Malformed);
        }
        Ok(Self {
            kind,
            version,
            payload: encoded[HEADER..].to_vec(),
        })
    }
}
fn validate_header(
    kind: u8,
    version: u16,
    size: usize,
    limits: DecodeLimits,
) -> Result<(), ObjectError> {
    if version != VERSION {
        return Err(ObjectError::UnsupportedVersion);
    }
    if size > limits.max_total_payload {
        return Err(ObjectError::LimitExceeded);
    }
    match kind {
        0 if size == 0 => Ok(()),
        1 if size > 0 && size <= limits.max_chunk_bytes.min(64 * 1024) => Ok(()),
        1 if size > limits.max_chunk_bytes.min(64 * 1024) => Err(ObjectError::LimitExceeded),
        2 if size == 72 => Ok(()),
        3 if size == 104 => Ok(()),
        0..=3 => Err(ObjectError::Malformed),
        _ => Err(ObjectError::WrongKind),
    }
}
/// Verify both content address and equality before deduplication; never overwrite.
pub fn insert_verified(
    objects: &mut BTreeMap<ObjectId, Object>,
    id: ObjectId,
    object: Object,
) -> Result<(), ObjectError> {
    if object.id() != id {
        return Err(ObjectError::HashMismatch);
    }
    if let Some(existing) = objects.get(&id) {
        if *existing != object {
            return Err(ObjectError::Collision);
        }
    } else {
        objects.insert(id, object);
    }
    Ok(())
}

#[derive(Debug)]
pub struct Export {
    pub root: ObjectId,
    /// Deterministically ordered newly required objects, excluding trusted known roots.
    pub objects: BTreeMap<ObjectId, Object>,
}
fn emit_chunk(
    chunk: &Chunk,
    known: &BTreeSet<ObjectId>,
    objects: &mut BTreeMap<ObjectId, Object>,
) -> Result<(), ObjectError> {
    if !known.contains(&chunk.hash) {
        insert_verified(
            objects,
            chunk.hash,
            Object {
                kind: 1,
                version: VERSION,
                payload: chunk.text.as_bytes().to_vec(),
            },
        )?;
    }
    Ok(())
}
fn emit(
    node: &Node,
    known: &BTreeSet<ObjectId>,
    objects: &mut BTreeMap<ObjectId, Object>,
) -> Result<(), ObjectError> {
    if known.contains(&node.hash) {
        return Ok(());
    }
    let object = match &node.kind {
        Kind::Leaf(piece) => Object {
            kind: 2,
            version: VERSION,
            payload: leaf_payload(
                piece.source.hash,
                [
                    piece.range.start,
                    piece.range.end,
                    node.bytes,
                    node.lines.breaks,
                    node.lines.trailing,
                ],
            )
            .to_vec(),
        },
        Kind::Branch { left, right } => Object {
            kind: 3,
            version: VERSION,
            payload: branch_payload(
                left.hash,
                right.hash,
                [
                    node.bytes,
                    node.lines.breaks,
                    node.lines.trailing,
                    node.pieces,
                    node.height,
                ],
            )
            .to_vec(),
        },
    };
    if let Some(existing) = objects.get(&node.hash) {
        if *existing != object {
            return Err(ObjectError::Collision);
        }
        return Ok(());
    }
    insert_verified(objects, node.hash, object)?;
    match &node.kind {
        Kind::Leaf(piece) => emit_chunk(&piece.source, known, objects)?,
        Kind::Branch { left, right } => {
            emit(left, known, objects)?;
            emit(right, known, objects)?;
        }
    }
    Ok(())
}
impl SourceBuffer {
    /// Representation digest, not SHA-256 of flattened source bytes.
    pub fn object_root(&self) -> ObjectId {
        self.root
            .as_ref()
            .map_or_else(|| hash(0, VERSION, &[]), |node| node.hash)
    }
    /// `known` MUST contain only verified objects whose complete dependencies are
    /// already retained by the caller. Known subtree roots prune traversal.
    pub fn export_objects(&self, known: &BTreeSet<ObjectId>) -> Result<Export, ObjectError> {
        let root = self.object_root();
        let mut objects = BTreeMap::new();
        if let Some(node) = &self.root {
            emit(node, known, &mut objects)?;
        } else if !known.contains(&root) {
            objects.insert(
                root,
                Object {
                    kind: 0,
                    version: VERSION,
                    payload: Vec::new(),
                },
            );
        }
        Ok(Export { root, objects })
    }
}

fn number(payload: &[u8], offset: usize) -> Result<usize, ObjectError> {
    usize::try_from(u64::from_le_bytes(
        payload[offset..offset + 8].try_into().unwrap(),
    ))
    .map_err(|_| ObjectError::LimitExceeded)
}
fn reference(payload: &[u8], offset: usize) -> ObjectId {
    payload[offset..offset + 32].try_into().unwrap()
}
struct Loader<'a> {
    objects: &'a BTreeMap<ObjectId, Object>,
    limits: DecodeLimits,
    charged: HashSet<ObjectId>,
    payload_bytes: usize,
    visiting: HashSet<ObjectId>,
    nodes: HashMap<ObjectId, Arc<Node>>,
    chunks: HashMap<ObjectId, Arc<Chunk>>,
}
impl Loader<'_> {
    fn object(&mut self, id: ObjectId) -> Result<&Object, ObjectError> {
        let object = self.objects.get(&id).ok_or(ObjectError::MissingObject)?;
        if self.charged.insert(id) {
            if self.charged.len() > self.limits.max_objects {
                return Err(ObjectError::LimitExceeded);
            }
            self.payload_bytes = self
                .payload_bytes
                .checked_add(object.payload.len())
                .filter(|n| *n <= self.limits.max_total_payload)
                .ok_or(ObjectError::LimitExceeded)?;
            validate_header(
                object.kind,
                object.version,
                object.payload.len(),
                self.limits,
            )?;
            if object.id() != id {
                return Err(ObjectError::HashMismatch);
            }
        }
        Ok(object)
    }
    fn chunk(&mut self, id: ObjectId) -> Result<Arc<Chunk>, ObjectError> {
        if let Some(chunk) = self.chunks.get(&id) {
            return Ok(chunk.clone());
        }
        let object = self.object(id)?;
        if object.kind != 1 {
            return Err(ObjectError::WrongKind);
        }
        let text = std::str::from_utf8(&object.payload).map_err(|_| ObjectError::InvalidSource)?;
        let chunk = Chunk::new(Arc::from(text));
        self.chunks.insert(id, chunk.clone());
        Ok(chunk)
    }
    fn node(&mut self, id: ObjectId, depth: usize) -> Result<Arc<Node>, ObjectError> {
        if depth > self.limits.max_depth {
            return Err(ObjectError::LimitExceeded);
        }
        if let Some(node) = self.nodes.get(&id) {
            if depth
                .checked_add(node.height - 1)
                .is_none_or(|value| value > self.limits.max_depth)
            {
                return Err(ObjectError::LimitExceeded);
            }
            return Ok(node.clone());
        }
        if !self.visiting.insert(id) {
            return Err(ObjectError::InvalidTree);
        }
        let object = self.object(id)?;
        // Fixed-size payloads are copied to stack before recursive mutation.
        if !matches!(object.kind, 2 | 3) {
            return Err(ObjectError::WrongKind);
        }
        let mut payload = [0u8; 104];
        let size = object.payload.len();
        payload[..size].copy_from_slice(&object.payload);
        let kind = object.kind;
        let node = if kind == 2 {
            let start = number(&payload, 32)?;
            let end = number(&payload, 40)?;
            let bytes = number(&payload, 48)?;
            if bytes == 0
                || bytes > self.limits.max_source_bytes
                || start.checked_add(bytes) != Some(end)
            {
                return Err(ObjectError::InvalidTree);
            }
            let breaks = number(&payload, 56)?;
            let trailing = number(&payload, 64)?;
            let chunk = self.chunk(reference(&payload, 0))?;
            if end > chunk.text.len()
                || !chunk.text.is_char_boundary(start)
                || !chunk.text.is_char_boundary(end)
            {
                return Err(ObjectError::InvalidSource);
            }
            let node = Node::leaf(Piece {
                source: chunk,
                range: start..end,
            });
            if node.lines.breaks != breaks || node.lines.trailing != trailing {
                return Err(ObjectError::InvalidTree);
            }
            node
        } else {
            let bytes = number(&payload, 64)?;
            let breaks = number(&payload, 72)?;
            let trailing = number(&payload, 80)?;
            let pieces = number(&payload, 88)?;
            let height = number(&payload, 96)?;
            if bytes == 0
                || bytes > self.limits.max_source_bytes
                || height > self.limits.max_depth
                || pieces > bytes
            {
                return Err(ObjectError::LimitExceeded);
            }
            let left = self.node(reference(&payload, 0), depth + 1)?;
            let right = self.node(reference(&payload, 32), depth + 1)?;
            if left.bytes.checked_add(right.bytes) != Some(bytes)
                || left.pieces.checked_add(right.pieces) != Some(pieces)
                || left.height.abs_diff(right.height) > 1
                || 1 + left.height.max(right.height) != height
            {
                return Err(ObjectError::InvalidTree);
            }
            let node = Node::branch(left, right);
            if node.lines.breaks != breaks || node.lines.trailing != trailing {
                return Err(ObjectError::InvalidTree);
            }
            node
        };
        if node.hash != id {
            return Err(ObjectError::HashMismatch);
        }
        self.visiting.remove(&id);
        self.nodes.insert(id, node.clone());
        Ok(node)
    }
}
/// Load a verified immutable source graph without flattening. All persisted
/// references are typed; quotas apply to reachable unique objects and logical
/// source bytes, including repeated references to the same subtree.
pub fn load(
    root: ObjectId,
    objects: &BTreeMap<ObjectId, Object>,
    limits: DecodeLimits,
) -> Result<SourceBuffer, ObjectError> {
    // Never allow caller configuration to disable stack-depth safety.
    let limits = DecodeLimits {
        max_depth: limits.max_depth.min(128),
        ..limits
    };
    let mut loader = Loader {
        objects,
        limits,
        charged: HashSet::new(),
        payload_bytes: 0,
        visiting: HashSet::new(),
        nodes: HashMap::new(),
        chunks: HashMap::new(),
    };
    if loader.object(root)?.kind == 0 {
        return Ok(SourceBuffer { root: None });
    }
    Ok(SourceBuffer {
        root: Some(loader.node(root, 1)?),
    })
}
