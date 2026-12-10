//! DEX 038+ dynamic linkage metadata.
//!
//! Parses call_site_id_item and method_handle_item tables through the DEX
//! map_list. Encoded call-site arrays are structurally validated before they
//! are exposed to the runtime. This module does not execute call sites.
use std::collections::HashSet;

const HEADER_SIZE: usize = 0x70;
const MAP_CALL_SITE_ID_ITEM: u16 = 0x0007;
const MAP_METHOD_HANDLE_ITEM: u16 = 0x0008;
const MAX_TABLE_ITEMS: usize = 1_000_000;
const MAX_ENCODED_VALUES: usize = 1_000_000;
const MAX_NESTING_DEPTH: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DexLinkageError {
    Truncated, InvalidMagic, UnsupportedVersion, InvalidHeader, InvalidMap,
    DuplicateMapEntry, InvalidTable, InvalidIndex, InvalidHandleKind,
    InvalidEncodedValue, InvalidEncodedArray, NestingLimit, ResourceLimit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum MethodHandleKind {
    StaticPut = 0, StaticGet = 1, InstancePut = 2, InstanceGet = 3,
    InvokeStatic = 4, InvokeInstance = 5, InvokeConstructor = 6,
    InvokeDirect = 7, InvokeInterface = 8,
}
impl MethodHandleKind {
    fn parse(value: u16) -> Result<Self, DexLinkageError> {
        match value {
            0 => Ok(Self::StaticPut), 1 => Ok(Self::StaticGet),
            2 => Ok(Self::InstancePut), 3 => Ok(Self::InstanceGet),
            4 => Ok(Self::InvokeStatic), 5 => Ok(Self::InvokeInstance),
            6 => Ok(Self::InvokeConstructor), 7 => Ok(Self::InvokeDirect),
            8 => Ok(Self::InvokeInterface), _ => Err(DexLinkageError::InvalidHandleKind),
        }
    }
    pub fn references_field(self) -> bool {
        matches!(self, Self::StaticPut | Self::StaticGet | Self::InstancePut | Self::InstanceGet)
    }
    /// Reconstructs a kind from the value used to encode it in a method_handle
    /// item or a boxed runtime object. Returns None for non-kind values.
    pub fn from_value(value: i32) -> Option<Self> {
        match value {
            0 => Some(Self::StaticPut), 1 => Some(Self::StaticGet),
            2 => Some(Self::InstancePut), 3 => Some(Self::InstanceGet),
            4 => Some(Self::InvokeStatic), 5 => Some(Self::InvokeInstance),
            6 => Some(Self::InvokeConstructor), 7 => Some(Self::InvokeDirect),
            8 => Some(Self::InvokeInterface),
            _ => None,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DexMethodHandle { pub index: u32, pub kind: MethodHandleKind, pub member_index: u32 }
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DexCallSite { pub index: u32, pub encoded_array_offset: u32, pub value_count: u32 }
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DexLinkageMetadata {
    pub dex_version: u16, pub call_sites: Vec<DexCallSite>, pub method_handles: Vec<DexMethodHandle>,
}
#[derive(Debug, Clone, Copy)]
struct MapEntry { item_type: u16, size: u32, offset: u32 }

fn read_u16(b: &[u8], o: usize) -> Result<u16, DexLinkageError> {
    let s=b.get(o..o.checked_add(2).ok_or(DexLinkageError::Truncated)?).ok_or(DexLinkageError::Truncated)?;
    Ok(u16::from_le_bytes([s[0],s[1]]))
}
fn read_u32(b: &[u8], o: usize) -> Result<u32, DexLinkageError> {
    let s=b.get(o..o.checked_add(4).ok_or(DexLinkageError::Truncated)?).ok_or(DexLinkageError::Truncated)?;
    Ok(u32::from_le_bytes([s[0],s[1],s[2],s[3]]))
}
fn checked_table(b: &[u8], offset: u32, count: u32, item_size: usize) -> Result<std::ops::Range<usize>, DexLinkageError> {
    let n=usize::try_from(count).map_err(|_| DexLinkageError::InvalidTable)?;
    let start=usize::try_from(offset).map_err(|_| DexLinkageError::InvalidTable)?;
    if n>MAX_TABLE_ITEMS { return Err(DexLinkageError::ResourceLimit); }
    if n==0 { return Ok(start..start); }
    if start<HEADER_SIZE || start%4!=0 { return Err(DexLinkageError::InvalidTable); }
    let end=start.checked_add(n.checked_mul(item_size).ok_or(DexLinkageError::InvalidTable)?)
        .filter(|e| *e<=b.len()).ok_or(DexLinkageError::InvalidTable)?;
    Ok(start..end)
}
fn read_uleb128(b: &[u8], cursor: &mut usize) -> Result<u32,DexLinkageError> {
    let mut value=0u32;
    for i in 0..5 {
        let byte=*b.get(*cursor).ok_or(DexLinkageError::Truncated)?;
        *cursor+=1;
        if i==4 && byte&0xf0!=0 { return Err(DexLinkageError::InvalidEncodedValue); }
        value|=u32::from(byte&0x7f)<<(i*7);
        if byte&0x80==0 { return Ok(value); }
    }
    Err(DexLinkageError::InvalidEncodedValue)
}
fn read_map(b: &[u8], offset: u32) -> Result<Vec<MapEntry>,DexLinkageError> {
    let start=usize::try_from(offset).map_err(|_| DexLinkageError::InvalidMap)?;
    if start<HEADER_SIZE || start%4!=0 { return Err(DexLinkageError::InvalidMap); }
    let count=usize::try_from(read_u32(b,start)?).map_err(|_| DexLinkageError::InvalidMap)?;
    if count==0 || count>65_536 { return Err(DexLinkageError::InvalidMap); }
    let end=start.checked_add(4).and_then(|v| v.checked_add(count.checked_mul(12)?))
        .filter(|e| *e<=b.len()).ok_or(DexLinkageError::InvalidMap)?;
    let mut entries=Vec::with_capacity(count);
    let mut seen=HashSet::with_capacity(count);
    for i in 0..count {
        let at=start+4+i*12;
        let item_type=read_u16(b,at)?;
        let unused=read_u16(b,at+2)?;
        let size=read_u32(b,at+4)?;
        let item_offset=read_u32(b,at+8)?;
        if unused!=0 { return Err(DexLinkageError::InvalidMap); }
        if !seen.insert(item_type) { return Err(DexLinkageError::DuplicateMapEntry); }
        if size>0 && (item_offset as usize)<HEADER_SIZE || (size>0 && item_offset as usize>=b.len()) {
            return Err(DexLinkageError::InvalidMap);
        }
        entries.push(MapEntry { item_type,size,offset:item_offset });
    }
    if end>b.len() { return Err(DexLinkageError::InvalidMap); }
    Ok(entries)
}
struct EncodedValueValidator<'a> {
    bytes:&'a [u8], string_count:u32,type_count:u32,field_count:u32,
    method_count:u32,proto_count:u32,handle_count:u32,visited:usize,
}
impl<'a> EncodedValueValidator<'a> {
    fn consume(&self,c:&mut usize,n:usize)->Result<(),DexLinkageError>{
        let end=c.checked_add(n).ok_or(DexLinkageError::Truncated)?;
        if end>self.bytes.len(){return Err(DexLinkageError::Truncated)}
        *c=end; Ok(())
    }
    fn index(&self,c:&mut usize,arg:u8,max:u32)->Result<(),DexLinkageError>{
        if arg>3{return Err(DexLinkageError::InvalidEncodedValue)}
        let width=usize::from(arg)+1;
        let end=c.checked_add(width).ok_or(DexLinkageError::Truncated)?;
        let raw=self.bytes.get(*c..end).ok_or(DexLinkageError::Truncated)?;
        let mut value=0u64;
        for (i,v) in raw.iter().enumerate(){value|=u64::from(*v)<<(i*8);}
        *c=end;
        if value>=u64::from(max){return Err(DexLinkageError::InvalidIndex)}
        Ok(())
    }
    fn array(&mut self,c:&mut usize,depth:usize)->Result<(),DexLinkageError>{
        let count=read_uleb128(self.bytes,c)? as usize;
        if count>MAX_ENCODED_VALUES{return Err(DexLinkageError::ResourceLimit)}
        for _ in 0..count{self.value(c,depth+1)?}
        Ok(())
    }
    fn annotation(&mut self,c:&mut usize,depth:usize)->Result<(),DexLinkageError>{
        let ty=read_uleb128(self.bytes,c)?;
        if ty>=self.type_count{return Err(DexLinkageError::InvalidIndex)}
        let count=read_uleb128(self.bytes,c)? as usize;
        if count>MAX_ENCODED_VALUES{return Err(DexLinkageError::ResourceLimit)}
        for _ in 0..count{
            if read_uleb128(self.bytes,c)? >= self.string_count{return Err(DexLinkageError::InvalidIndex)}
            self.value(c,depth+1)?;
        }
        Ok(())
    }
    fn value(&mut self,c:&mut usize,depth:usize)->Result<(),DexLinkageError>{
        if depth>MAX_NESTING_DEPTH{return Err(DexLinkageError::NestingLimit)}
        self.visited=self.visited.checked_add(1).ok_or(DexLinkageError::ResourceLimit)?;
        if self.visited>MAX_ENCODED_VALUES{return Err(DexLinkageError::ResourceLimit)}
        let h=*self.bytes.get(*c).ok_or(DexLinkageError::Truncated)?; *c+=1;
        let t=h&0x1f; let a=h>>5;
        match t {
            0x00 => {if a!=0{return Err(DexLinkageError::InvalidEncodedValue)} self.consume(c,1)?},
            0x02|0x03 => {if a>1{return Err(DexLinkageError::InvalidEncodedValue)} self.consume(c,usize::from(a)+1)?},
            0x04|0x10 => {if a>3{return Err(DexLinkageError::InvalidEncodedValue)} self.consume(c,usize::from(a)+1)?},
            0x06|0x11 => {if a>7{return Err(DexLinkageError::InvalidEncodedValue)} self.consume(c,usize::from(a)+1)?},
            0x15=>self.index(c,a,self.proto_count)?,
            0x16=>self.index(c,a,self.handle_count)?,
            0x17=>self.index(c,a,self.string_count)?,
            0x18=>self.index(c,a,self.type_count)?,
            0x19|0x1b=>self.index(c,a,self.field_count)?,
            0x1a=>self.index(c,a,self.method_count)?,
            0x1c=>{if a!=0{return Err(DexLinkageError::InvalidEncodedValue)} self.array(c,depth)?},
            0x1d=>{if a!=0{return Err(DexLinkageError::InvalidEncodedValue)} self.annotation(c,depth)?},
            0x1e=>{if a!=0{return Err(DexLinkageError::InvalidEncodedValue)}},
            0x1f=>{if a>1{return Err(DexLinkageError::InvalidEncodedValue)}},
            _=>return Err(DexLinkageError::InvalidEncodedValue),
        }
        Ok(())
    }
}

/// Parse DEX dynamic-linkage tables and validate call-site encoded arrays.
pub fn inspect_dex_linkage(bytes:&[u8])->Result<DexLinkageMetadata,DexLinkageError>{
    if bytes.len()<HEADER_SIZE{return Err(DexLinkageError::Truncated)}
    if bytes.get(0..4)!=Some(&b"dex\n"[..]) || bytes[7]!=0
        || !bytes.get(4..7).is_some_and(|v|v.iter().all(u8::is_ascii_digit)){
        return Err(DexLinkageError::InvalidMagic)
    }
    let version=std::str::from_utf8(&bytes[4..7]).map_err(|_|DexLinkageError::InvalidMagic)?
        .parse::<u16>().map_err(|_|DexLinkageError::InvalidMagic)?;
    if version<35{return Err(DexLinkageError::UnsupportedVersion)}
    let file_size=read_u32(bytes,0x20)? as usize;
    if file_size<HEADER_SIZE || file_size>bytes.len(){return Err(DexLinkageError::InvalidHeader)}
    let b=&bytes[..file_size];
    if read_u32(b,0x24)? as usize!=HEADER_SIZE || read_u32(b,0x28)?!=0x1234_5678{
        return Err(DexLinkageError::InvalidHeader)
    }
    if version<38{return Ok(DexLinkageMetadata{dex_version:version,call_sites:Vec::new(),method_handles:Vec::new()})}
    let string_count=read_u32(b,0x38)?; let type_count=read_u32(b,0x40)?;
    let proto_count=read_u32(b,0x48)?; let field_count=read_u32(b,0x50)?;
    let method_count=read_u32(b,0x58)?; let map=read_map(b,read_u32(b,0x34)?)?;
    let mut method_handles=Vec::new(); let mut call_sites=Vec::new();
    if let Some(e)=map.iter().find(|e|e.item_type==MAP_METHOD_HANDLE_ITEM){
        let r=checked_table(b,e.offset,e.size,8)?;
        method_handles.try_reserve_exact(e.size as usize).map_err(|_|DexLinkageError::ResourceLimit)?;
        for i in 0..e.size{
            let at=r.start+i as usize*8; let kind=MethodHandleKind::parse(read_u16(b,at)?)?;
            if read_u16(b,at+2)?!=0 || read_u16(b,at+6)?!=0{return Err(DexLinkageError::InvalidTable)}
            let member=u32::from(read_u16(b,at+4)?);
            let max=if kind.references_field(){field_count}else{method_count};
            if member>=max{return Err(DexLinkageError::InvalidIndex)}
            method_handles.push(DexMethodHandle{index:i,kind,member_index:member});
        }
    }
    if let Some(e)=map.iter().find(|e|e.item_type==MAP_CALL_SITE_ID_ITEM){
        let r=checked_table(b,e.offset,e.size,4)?;
        call_sites.try_reserve_exact(e.size as usize).map_err(|_|DexLinkageError::ResourceLimit)?;
        for i in 0..e.size{
            let encoded=read_u32(b,r.start+i as usize*4)?;
            let mut cursor=encoded as usize;
            if cursor<HEADER_SIZE || cursor>=b.len(){return Err(DexLinkageError::InvalidEncodedArray)}
            let count=read_uleb128(b,&mut cursor)?;
            if count<3 || count as usize>MAX_ENCODED_VALUES{return Err(DexLinkageError::InvalidEncodedArray)}
            let mut v=EncodedValueValidator{bytes:b,string_count,type_count,field_count,method_count,proto_count,
                handle_count:method_handles.len() as u32,visited:0};
            for n in 0..count{
                let before=cursor; v.value(&mut cursor,0).map_err(|_|DexLinkageError::InvalidEncodedArray)?;
                // The bootstrap tuple is specified as method_handle, name string, method_type.
                if n==0 && b[before]&0x1f!=0x16{return Err(DexLinkageError::InvalidEncodedArray)}
                if n==1 && b[before]&0x1f!=0x17{return Err(DexLinkageError::InvalidEncodedArray)}
                if n==2 && b[before]&0x1f!=0x15{return Err(DexLinkageError::InvalidEncodedArray)}
            }
            call_sites.push(DexCallSite{index:i,encoded_array_offset:encoded,value_count:count});
        }
    }
    Ok(DexLinkageMetadata{dex_version:version,call_sites,method_handles})
}

#[cfg(test)]
mod tests {
    use super::*;
    fn base(version:&[u8;3])->Vec<u8>{
        let mut b=vec![0u8;HEADER_SIZE]; b[..8].copy_from_slice(b"dex\n000\0");
        b[4..7].copy_from_slice(version); b[0x20..0x24].copy_from_slice(&(HEADER_SIZE as u32).to_le_bytes());
        b[0x24..0x28].copy_from_slice(&(HEADER_SIZE as u32).to_le_bytes());
        b[0x28..0x2c].copy_from_slice(&0x1234_5678u32.to_le_bytes()); b
    }
    #[test] fn old_versions_return_empty_tables(){
        let m=inspect_dex_linkage(&base(b"035")).unwrap(); assert_eq!(m.dex_version,35);
        assert!(m.call_sites.is_empty()&&m.method_handles.is_empty());
    }
    #[test] fn handle_kinds_distinguish_fields_and_methods(){
        assert!(MethodHandleKind::StaticGet.references_field());
        assert!(MethodHandleKind::InstancePut.references_field());
        assert!(!MethodHandleKind::InvokeStatic.references_field());
        assert!(!MethodHandleKind::InvokeInterface.references_field());
    }
    #[test] fn invalid_handle_kind_is_rejected(){
        assert_eq!(MethodHandleKind::parse(9),Err(DexLinkageError::InvalidHandleKind));
    }
    #[test] fn truncated_and_bad_magic_are_rejected(){
        assert_eq!(inspect_dex_linkage(&[0;20]),Err(DexLinkageError::Truncated));
        let mut b=base(b"038"); b[0]=b'x';
        assert_eq!(inspect_dex_linkage(&b),Err(DexLinkageError::InvalidMagic));
    }
    #[test] fn invalid_map_offset_is_rejected(){
        let mut b=base(b"038"); b[0x34..0x38].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(inspect_dex_linkage(&b),Err(DexLinkageError::InvalidMap));
    }
    #[test] fn malformed_encoded_value_is_rejected(){
        let b=[0x7f]; let mut v=EncodedValueValidator{bytes:&b,string_count:0,type_count:0,field_count:0,
            method_count:0,proto_count:0,handle_count:0,visited:0};
        let mut c=0; assert_eq!(v.value(&mut c,0),Err(DexLinkageError::InvalidEncodedValue));
    }
}
