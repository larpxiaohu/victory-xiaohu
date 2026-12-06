//! Upload memory for bytes the CPU sends to buffers in the card's memory.
//! A user cuts a piece of `n` bytes, writes the bytes into it, and queues a
//! copy out of it; the submission that takes the copy marks the piece taken
//! by its number. Pieces are cut from arenas of [`ARENA`] bytes, and an arena
//! is cut from again once nothing waits in it and the highest submission
//! that took a piece of it has finished. A piece of more than
//! [`ARENA_PIECE_MOST`] bytes is an upload buffer of its own, which the
//! caller retires once its copy is on a queue.
//!
//! Each user keeps its own [`Staging`] behind its own lock (the buffer
//! objects' uploads, `crate::shadow`; the fed heap, `crate::heapfeed`): the
//! arenas are written only under it.
//!
//! The lock protects the arenas; the host's call that makes upload memory is
//! made with no lock held, since the submitting thread waits for the users'
//! locks. So [`Staging::cut`] never makes memory: where no arena has room
//! and none is free, or the piece is a buffer of its own, it says what is
//! wanted ([`Want`]). The user lets its lock go, has it made
//! ([`Want::make`]), takes the lock again and cuts the piece from what was
//! made ([`Staging::cut_with`]). Arenas are only ever added: one made by a
//! thread that another thread's arena overtook meanwhile is a spare.
//!
//! What the users keep for it: a piece's bytes are read and its copy queued
//! in one section of the user's lock, the cut included, so that a later
//! copy holds later bytes whichever threads make them.

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::host::host;

/// Bytes of an upload arena.
const ARENA: u64 = 16 << 20;
/// An upload of more than this gets a buffer of its own.
const ARENA_PIECE_MOST: u64 = 4 << 20;
/// Idle duration before surplus upload arenas are released (15 s).
const ARENA_IDLE_US: u64 = 15_000_000;
/// Minimum hot upload arenas retained even when idle.
const MIN_HOT_ARENAS: usize = 2;

/// Upload memory cut for one upload: the CPU writes the piece, and the
/// copy of the submission that takes it reads it.
pub(crate) struct Piece {
    pub(crate) buffer: ID3D12Resource,
    /// Where the piece begins in `buffer`.
    pub(crate) offset: u64,
    /// Where the CPU writes it (`buffer`'s mapping at `offset`).
    pub(crate) data: *mut u8,
    /// The arena it was cut from; none for a buffer of its own.
    pub(crate) arena: Option<usize>,
}

/// One arena of upload memory.
struct Arena {
    buffer: ID3D12Resource,
    data: *mut u8,
    /// Bytes cut since it was last (re)started.
    used: u64,
    /// Pieces cut and not yet taken by a submission.
    waiting: u32,
    /// The highest submission that took a piece of it: it is used again
    /// once that one has finished and nothing waits in it.
    sent_in: u64,
    /// Last time this arena was used (`crate::host::now_us()`).
    last_used_us: u64,
}

/// A user's arenas.
pub(crate) struct Staging {
    /// Indexed by stable arena slot; `None`: evicted idle arena slot ready for reuse.
    arenas: Vec<Option<Arena>>,
    /// The arena pieces are cut from now.
    current: Option<usize>,
    /// The name its arenas are given on the host.
    name: &'static str,
    /// Told of every upload buffer made: whether an arena, and its bytes.
    made: fn(bool, u64),
}

// SAFETY: the arenas' mappings are written only by the holder of the
// `Staging` (each user keeps it behind its own lock); D3D12 objects are
// free-threaded.
unsafe impl Send for Staging {}

impl Staging {
    /// No arenas yet. `name`: what its arenas are called on the host;
    /// `made`: told of each upload buffer made (whether an arena, bytes).
    pub(crate) const fn new(name: &'static str, made: fn(bool, u64)) -> Staging {
        Staging { arenas: Vec::new(), current: None, name, made }
    }

    /// Evicts completed, idle surplus arenas older than [`ARENA_IDLE_US`]
    /// while keeping at least [`MIN_HOT_ARENAS`] hot arenas alive. Dropped via
    /// `xiaohu-drop` so COM release never blocks under the caller's lock.
    fn evict_idle(&mut self, finished: u64) {
        let mut live = self.arenas.iter().filter(|slot| slot.is_some()).count();
        if live <= MIN_HOT_ARENAS {
            return;
        }
        let now = crate::host::now_us();
        let current = self.current;
        for (i, slot) in self.arenas.iter_mut().enumerate() {
            if live <= MIN_HOT_ARENAS {
                break;
            }
            let can_evict = slot.as_ref().is_some_and(|a| {
                Some(i) != current
                    && a.waiting == 0
                    && a.sent_in <= finished
                    && now.saturating_sub(a.last_used_us) >= ARENA_IDLE_US
            });
            if can_evict && let Some(evicted) = slot.take() {
                live -= 1;
                crate::host::drop_later(evicted.buffer);
            }
        }
    }

    /// Upload memory for `len` bytes: from an arena, or a buffer of its own
    /// over [`ARENA_PIECE_MOST`]. Makes nothing: where that takes upload
    /// memory not yet made, what is wanted, which the caller makes with its
    /// lock let go and cuts from with [`Staging::cut_with`].
    pub(crate) fn cut(&mut self, len: u64) -> Result<Piece, Want> {
        let (name, made) = (self.name, self.made);
        let want = |own| Want { len, own, name, made };
        if len > ARENA_PIECE_MOST {
            return Err(want(true));
        }
        let finished = crate::host::finished();
        self.evict_idle(finished);
        let piece = len.max(1).next_multiple_of(16);
        let need_new = self
            .current
            .is_none_or(|i| self.arenas.get(i).and_then(Option::as_ref).is_none_or(|a| a.used + piece > ARENA));
        if need_new {
            let current = self.current;
            // Prefer the most recently used free arena so burst spares stay
            // untouched and age out cleanly after [`ARENA_IDLE_US`].
            let free = self
                .arenas
                .iter()
                .enumerate()
                .filter_map(|(i, slot)| {
                    let a = slot.as_ref()?;
                    (Some(i) != current && a.waiting == 0 && a.sent_in <= finished)
                        .then_some((a.last_used_us, i))
                })
                .max_by_key(|&(last_used, _)| last_used)
                .map(|(_, i)| i);
            let Some(i) = free else {
                return Err(want(false));
            };
            if let Some(a) = self.arenas[i].as_mut() {
                a.used = 0;
            }
            self.current = Some(i);
        }
        Ok(self.cut_current(piece))
    }

    /// Upload memory for `len` bytes from `made` (a [`Want`]'s, made with
    /// no lock held): a buffer of its own is the piece; an arena is added
    /// to the arenas, becomes the current one if that has no room for the
    /// piece, and the piece is cut from the current one. `Err(made)`, with
    /// nothing changed, where `made` cannot hold the piece (an arena for a
    /// piece over [`ARENA_PIECE_MOST`], a buffer of its own shorter than
    /// `len`): never for the `len` of the [`Want`] it was made for. The
    /// caller drops it with its lock let go.
    pub(crate) fn cut_with(&mut self, len: u64, made: Made) -> Result<Piece, Made> {
        if made.own {
            if made.len < len {
                return Err(made);
            }
            return Ok(Piece { buffer: made.buffer, offset: 0, data: made.data, arena: None });
        }
        if len > ARENA_PIECE_MOST {
            return Err(made);
        }
        let arena = Arena {
            buffer: made.buffer,
            data: made.data,
            used: 0,
            waiting: 0,
            sent_in: 0,
            last_used_us: crate::host::now_us(),
        };
        let idx = match self.arenas.iter().position(Option::is_none) {
            Some(i) => {
                self.arenas[i] = Some(arena);
                i
            }
            None => {
                self.arenas.push(Some(arena));
                self.arenas.len() - 1
            }
        };
        let piece = len.max(1).next_multiple_of(16);
        let need_new = self
            .current
            .is_none_or(|i| self.arenas.get(i).and_then(Option::as_ref).is_none_or(|a| a.used + piece > ARENA));
        if need_new {
            self.current = Some(idx);
        }
        Ok(self.cut_current(piece))
    }

    /// [`Staging::cut_with`] of `made` where there is some and it holds the
    /// piece, else [`Staging::cut`]. What of `made` is not used stays in it,
    /// for the caller to drop with its lock let go.
    pub(crate) fn cut_from(&mut self, len: u64, made: &mut Option<Made>) -> Result<Piece, Want> {
        match made.take().map(|m| self.cut_with(len, m)) {
            Some(Ok(piece)) => Ok(piece),
            Some(Err(m)) => {
                *made = Some(m);
                self.cut(len)
            }
            None => self.cut(len),
        }
    }

    /// A piece of `piece` bytes (on 16) from the current arena, which has
    /// room for it.
    fn cut_current(&mut self, piece: u64) -> Piece {
        let i = self.current.expect("an arena with room is current");
        let a = self.arenas[i].as_mut().expect("current arena is live");
        let at = a.used;
        a.used += piece;
        a.waiting += 1;
        a.last_used_us = crate::host::now_us();
        // SAFETY: inside the arena's mapping (`ARENA` bytes).
        Piece { buffer: a.buffer.clone(), offset: at, data: unsafe { a.data.add(at as usize) }, arena: Some(i) }
    }

    /// A piece cut from arena `arena` (a [`Piece`]'s) is taken by
    /// submission `number`: the arena is used again once that one has
    /// finished. Nothing for a buffer of its own.
    pub(crate) fn taken(&mut self, arena: Option<usize>, number: u64) {
        if let Some(i) = arena
            && let Some(Some(a)) = self.arenas.get_mut(i)
        {
            a.waiting = a.waiting.saturating_sub(1);
            a.sent_in = a.sent_in.max(number);
            a.last_used_us = crate::host::now_us();
        }
        if self.arenas.len() > MIN_HOT_ARENAS {
            self.evict_idle(crate::host::finished());
        }
    }
}

/// Upload memory a [`Staging::cut`] wants made: an arena, or a buffer of
/// its own of `len` bytes.
pub(crate) struct Want {
    len: u64,
    own: bool,
    name: &'static str,
    made: fn(bool, u64),
}

impl Want {
    /// Makes it on the host, with no lock of the user's held (the host's
    /// call may wait). `None` if the host made no upload buffer.
    pub(crate) fn make(self) -> Option<Made> {
        let host = host()?;
        let bytes = if self.own { self.len } else { ARENA };
        let (buffer, data) = host.upload_buffer(crate::hostmem::Pool::Upload, bytes)?;
        if !self.own {
            let name = self.name;
            crate::host::name(&buffer, || name.into());
        }
        (self.made)(!self.own, bytes);
        Some(Made { buffer, data, own: self.own, len: bytes })
    }
}

/// Upload memory made for a [`Want`], for [`Staging::cut_with`].
pub(crate) struct Made {
    buffer: ID3D12Resource,
    data: *mut u8,
    own: bool,
    len: u64,
}
