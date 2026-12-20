//! POSIX ACLs in their xattr form (system.posix_acl_access/default), and the
//! mode arithmetic the kernel's fs/posix_acl.c does for local filesystems:
//! creation from a default ACL, chmod, and setting an access ACL. FUSE leaves
//! all three to the filesystem.

pub const ACCESS: &[u8] = b"system.posix_acl_access";
pub const DEFAULT: &[u8] = b"system.posix_acl_default";

const VERSION: u32 = 2;
pub const USER_OBJ: u16 = 0x01;
pub const USER: u16 = 0x02;
pub const GROUP_OBJ: u16 = 0x04;
pub const GROUP: u16 = 0x08;
pub const MASK: u16 = 0x10;
pub const OTHER: u16 = 0x20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AclEntry {
    pub tag: u16,
    pub perm: u16,
    pub id: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Acl(pub Vec<AclEntry>);

impl Acl {
    pub fn parse(b: &[u8]) -> Option<Acl> {
        if b.len() < 4 || (b.len() - 4) % 8 != 0 || u32::from_le_bytes(b[0..4].try_into().unwrap()) != VERSION {
            return None;
        }
        let entries: Vec<AclEntry> = b[4..]
            .chunks(8)
            .map(|c| AclEntry {
                tag: u16::from_le_bytes([c[0], c[1]]),
                perm: u16::from_le_bytes([c[2], c[3]]),
                id: u32::from_le_bytes(c[4..8].try_into().unwrap()),
            })
            .collect();
        let acl = Acl(entries);
        acl.valid().then_some(acl)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut b = VERSION.to_le_bytes().to_vec();
        for e in &self.0 {
            b.extend_from_slice(&e.tag.to_le_bytes());
            b.extend_from_slice(&e.perm.to_le_bytes());
            b.extend_from_slice(&e.id.to_le_bytes());
        }
        b
    }

    /// Exactly one USER_OBJ, GROUP_OBJ and OTHER; a MASK if and only if there
    /// are named entries (at most one); permissions within rwx.
    fn valid(&self) -> bool {
        let count = |t| self.0.iter().filter(|e| e.tag == t).count();
        let named = count(USER) + count(GROUP);
        self.0.iter().all(|e| e.perm & !7 == 0 && matches!(e.tag, USER_OBJ | USER | GROUP_OBJ | GROUP | MASK | OTHER))
            && count(USER_OBJ) == 1
            && count(GROUP_OBJ) == 1
            && count(OTHER) == 1
            && count(MASK) <= 1
            && (named == 0 || count(MASK) == 1)
    }

    fn get_mut(&mut self, tag: u16) -> Option<&mut AclEntry> {
        self.0.iter_mut().find(|e| e.tag == tag)
    }

    /// posix_acl_equiv_mode: the mode bits the ACL implies, and whether the
    /// ACL says nothing more than they do.
    pub fn equiv_mode(&self) -> (u32, bool) {
        let mut mode = 0u32;
        let mut equiv = true;
        let mut mask = None;
        for e in &self.0 {
            match e.tag {
                USER_OBJ => mode |= (e.perm as u32 & 7) << 6,
                GROUP_OBJ => mode |= (e.perm as u32 & 7) << 3,
                OTHER => mode |= e.perm as u32 & 7,
                MASK => {
                    mask = Some(e.perm as u32 & 7);
                    equiv = false;
                }
                _ => equiv = false,
            }
        }
        if let Some(m) = mask {
            mode = (mode & !0o070) | (m << 3);
        }
        (mode, equiv)
    }

    /// posix_acl_create_masq: masks a copy of a default ACL with the
    /// requested mode. Returns the resulting permission bits and whether an
    /// access ACL must be stored.
    pub fn create_masq(&mut self, req_mode: u32) -> (u32, bool) {
        let mut mode = req_mode & 0o777;
        let mut not_equiv = false;
        let mut has_mask = false;
        for e in self.0.iter_mut() {
            match e.tag {
                USER_OBJ => {
                    e.perm &= ((mode >> 6) & 7) as u16;
                    mode &= ((e.perm as u32) << 6) | !0o700;
                }
                USER | GROUP => not_equiv = true,
                OTHER => {
                    e.perm &= (mode & 7) as u16;
                    mode &= e.perm as u32 | !0o007;
                }
                MASK => {
                    has_mask = true;
                    not_equiv = true;
                }
                _ => {}
            }
        }
        let g = if has_mask { MASK } else { GROUP_OBJ };
        if let Some(e) = self.get_mut(g) {
            e.perm &= ((mode >> 3) & 7) as u16;
            mode &= ((e.perm as u32) << 3) | !0o070;
        }
        (mode & 0o777, not_equiv)
    }

    /// posix_acl_chmod: carries a new mode into the ACL.
    pub fn chmod(&mut self, mode: u32) {
        let has_mask = self.0.iter().any(|e| e.tag == MASK);
        for e in self.0.iter_mut() {
            match e.tag {
                USER_OBJ => e.perm = ((mode >> 6) & 7) as u16,
                OTHER => e.perm = (mode & 7) as u16,
                MASK => e.perm = ((mode >> 3) & 7) as u16,
                GROUP_OBJ if !has_mask => e.perm = ((mode >> 3) & 7) as u16,
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acl(e: &[(u16, u16, u32)]) -> Acl {
        Acl(e.iter().map(|&(tag, perm, id)| AclEntry { tag, perm, id }).collect())
    }

    #[test]
    fn roundtrip_and_validation() {
        let a = acl(&[(USER_OBJ, 6, 0), (USER, 7, 1000), (GROUP_OBJ, 4, 0), (MASK, 7, 0), (OTHER, 4, 0)]);
        assert_eq!(Acl::parse(&a.to_bytes()), Some(a));
        // A named entry without a mask is invalid.
        let bad = acl(&[(USER_OBJ, 6, 0), (USER, 7, 1000), (GROUP_OBJ, 4, 0), (OTHER, 4, 0)]);
        assert_eq!(Acl::parse(&bad.to_bytes()), None);
        assert_eq!(Acl::parse(b"\x02\0\0\0\x01"), None);
    }

    #[test]
    fn equiv() {
        let a = acl(&[(USER_OBJ, 6, 0), (GROUP_OBJ, 4, 0), (OTHER, 4, 0)]);
        assert_eq!(a.equiv_mode(), (0o644, true));
        let b = acl(&[(USER_OBJ, 7, 0), (USER, 7, 5), (GROUP_OBJ, 5, 0), (MASK, 1, 0), (OTHER, 0, 0)]);
        assert_eq!(b.equiv_mode(), (0o710, false));
    }

    #[test]
    fn create_from_default() {
        // setfacl -d -m u:1000:rwx on a dir with default other r-x.
        let mut d = acl(&[(USER_OBJ, 7, 0), (USER, 7, 1000), (GROUP_OBJ, 5, 0), (MASK, 7, 0), (OTHER, 5, 0)]);
        // open(..., 0666): the mask limits named entries, umask is not used.
        let (mode, store) = d.create_masq(0o666);
        assert_eq!(mode, 0o666 & 0o765);
        assert!(store);
        assert_eq!(d.0.iter().find(|e| e.tag == MASK).unwrap().perm, 6);
    }

    #[test]
    fn chmod_updates_mask() {
        let mut a = acl(&[(USER_OBJ, 7, 0), (USER, 7, 5), (GROUP_OBJ, 5, 0), (MASK, 7, 0), (OTHER, 5, 0)]);
        a.chmod(0o640);
        assert_eq!(a.equiv_mode().0, 0o640);
        assert_eq!(a.0.iter().find(|e| e.tag == GROUP_OBJ).unwrap().perm, 5);
    }
}
