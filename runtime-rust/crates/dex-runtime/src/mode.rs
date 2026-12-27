//! Execution policy for Stride's single Android runtime: Auto (JIT when the
//! probe proved it and the translator ships), Force JIT, Force interpreter.
use std::fmt;
pub const BLOCK_JIT_IMPLEMENTED: bool = true;
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExecutionMode { #[default] JitLess, Jit, Auto }
impl ExecutionMode {
 pub fn from_stored(v:&str)->Option<Self>{match v{"jitless"|"jitLess"|"fullyJitLess"|"jitlessP12"=>Some(Self::JitLess),"jit"|"fullyJit"|"externalJIT"=>Some(Self::Jit),"auto"|"automatic"=>Some(Self::Auto),_=>None}}
 pub const fn as_u8(self)->u8{match self{Self::JitLess=>0,Self::Jit=>1,Self::Auto=>2}}
 pub const fn from_u8(v:u8)->Option<Self>{match v{0=>Some(Self::JitLess),1=>Some(Self::Jit),2=>Some(Self::Auto),_=>None}}
}
#[derive(Debug,Clone,Copy,PartialEq,Eq)] pub enum ManagedExecutionBackend{Interpreter}
#[derive(Debug,Clone,Copy,PartialEq,Eq)] pub enum UnavailableReason{JitNotAvailable,JitTranslatorNotImplemented}
impl fmt::Display for UnavailableReason{fn fmt(&self,f:&mut fmt::Formatter<'_>)->fmt::Result{f.write_str(match self{Self::JitNotAvailable=>"JIT executable memory is not available",Self::JitTranslatorNotImplemented=>"ARM64 block-JIT translator is not implemented"})}}
#[derive(Debug,Clone,Copy,PartialEq,Eq)] pub enum NativeExecutionBackend{Interpreter,BlockJit,Unavailable{reason:UnavailableReason}}
#[derive(Debug,Clone,Copy,PartialEq,Eq,Default)] pub struct RuntimeCapabilities{pub jit_available:bool}
#[derive(Debug,Clone,Copy,PartialEq,Eq)] pub struct ExecutionPlan{pub requested:ExecutionMode,pub effective:Option<ExecutionMode>,pub managed:ManagedExecutionBackend,pub native:NativeExecutionBackend,pub fell_back:bool,pub blocker:Option<UnavailableReason>}
impl ExecutionMode{
 pub fn resolve(self,caps:RuntimeCapabilities)->ExecutionPlan{self.resolve_allowing_fallback(caps,false)}
 pub fn resolve_allowing_fallback(self,caps:RuntimeCapabilities,allow:bool)->ExecutionPlan{
  let(effective,native,fell_back,blocker)=match self{
   Self::JitLess=>(Some(Self::JitLess),NativeExecutionBackend::Interpreter,false,None),
   Self::Jit if !caps.jit_available=>{let r=UnavailableReason::JitNotAvailable;if allow{(Some(Self::JitLess),NativeExecutionBackend::Interpreter,true,Some(r))}else{(None,NativeExecutionBackend::Unavailable{reason:r},false,Some(r))}},
   Self::Jit if !BLOCK_JIT_IMPLEMENTED=>{let r=UnavailableReason::JitTranslatorNotImplemented;if allow{(Some(Self::JitLess),NativeExecutionBackend::Interpreter,true,Some(r))}else{(None,NativeExecutionBackend::Unavailable{reason:r},false,Some(r))}},
   Self::Jit=>(Some(Self::Jit),NativeExecutionBackend::BlockJit,false,None),
   Self::Auto=>{ if caps.jit_available && BLOCK_JIT_IMPLEMENTED { (Some(Self::Jit),NativeExecutionBackend::BlockJit,false,None) } else { /* Auto is the documented "JIT if available, else interpreter" mode: an unproved translator is an expected condition, never a blocker. */ (Some(Self::JitLess),NativeExecutionBackend::Interpreter,false,None) } }};
  ExecutionPlan{requested:self,effective,managed:ManagedExecutionBackend::Interpreter,native,fell_back,blocker}
 }
}
#[cfg(test)] mod tests{use super::*;#[test]fn migrates(){assert_eq!(ExecutionMode::from_stored("jitlessP12"),Some(ExecutionMode::JitLess));assert_eq!(ExecutionMode::from_stored("externalJIT"),Some(ExecutionMode::Jit));}
#[test]fn jit_fails_closed(){let p=ExecutionMode::Jit.resolve(RuntimeCapabilities::default());assert_eq!(p.effective,None);assert_eq!(p.blocker,Some(UnavailableReason::JitNotAvailable));}
#[test]fn jit_uses_the_block_translator_when_the_probe_passed(){let p=ExecutionMode::Jit.resolve(RuntimeCapabilities{jit_available:true});assert_eq!(p.effective,Some(ExecutionMode::Jit));assert_eq!(p.native,NativeExecutionBackend::BlockJit);assert_eq!(p.blocker,None);}
#[test]fn fallback_is_explicit(){let p=ExecutionMode::Jit.resolve_allowing_fallback(RuntimeCapabilities::default(),true);assert_eq!(p.effective,Some(ExecutionMode::JitLess));assert!(p.fell_back);}
#[test]fn auto_mode_stores_and_round_trips(){assert_eq!(ExecutionMode::from_stored("auto"),Some(ExecutionMode::Auto));assert_eq!(ExecutionMode::from_u8(2),Some(ExecutionMode::Auto));assert_eq!(ExecutionMode::Auto.as_u8(),2);assert_eq!(ExecutionMode::default(),ExecutionMode::JitLess);}
#[test]fn auto_never_blocks_and_uses_jit_only_when_probed(){let p=ExecutionMode::Auto.resolve(RuntimeCapabilities{jit_available:true});assert_eq!(p.effective,Some(ExecutionMode::Jit));assert_eq!(p.native,NativeExecutionBackend::BlockJit);assert!(!p.fell_back);assert_eq!(p.blocker,None);let p=ExecutionMode::Auto.resolve(RuntimeCapabilities::default());assert_eq!(p.effective,Some(ExecutionMode::JitLess));assert_eq!(p.blocker,None);}}
