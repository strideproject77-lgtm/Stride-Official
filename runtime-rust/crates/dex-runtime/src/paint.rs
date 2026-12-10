//! Android Paint JNI bridge with managed per-object state.
use crate::jni::JniNativeRegistry;
use crate::types::Value;

fn id(a:&[Value])->Result<u32,String>{a.first().and_then(Value::as_object).filter(|v|*v!=0).ok_or_else(||"Paint receiver is null or invalid".into())}
fn int(a:&[Value],i:usize,d:i32)->i32{a.get(i).map(Value::as_int).unwrap_or(d)}
fn flt(a:&[Value],i:usize,d:f32)->f32{a.get(i).map(Value::as_float).unwrap_or(d)}
fn flag(v:bool)->Value{Value::Int(if v{1}else{0})}

/// Reads the text argument shared by the measureText/drawText overloads: a
/// managed String or CharSequence whose string form the runtime can read.
fn measure_source(e:&crate::jni::JniEnv<'_>,a:&[Value])->Result<String,String>{
 let text=a.get(1).and_then(Value::as_object).filter(|v|*v!=0)
  .ok_or("measureText text is null")?;
 e.get_string_utf(text).map(str::to_owned)
}

/// Reads a managed char[] into UTF-16 code units.
fn char_units(e:&crate::jni::JniEnv<'_>,handle:Value)->Result<Vec<u16>,String>{
 let id=handle.as_object().filter(|v|*v!=0).ok_or("char[] is null")?;
 let length=e.heap.array_length(id).map_err(|error|format!("char[] lookup failed: {error:?}"))?;
 let mut units=Vec::with_capacity(length);
 for index in 0..length{
  match e.heap.get_array_element(id,index as i32).map_err(|error|format!("char[] read failed: {error:?}"))?{
   Value::Int(unit)=>units.push(unit as u16),
   other=>return Err(format!("char[] element is not a char: {other:?}")),
  }
 }
 Ok(units)
}

fn register(j:&mut JniNativeRegistry){
 for proto in ["()V","(I)V","(Landroid/graphics/Paint;)V"]{
  j.register("Landroid/graphics/Paint;","<init>",proto,|e,a|{
   let p=id(a)?;
   let mut color=0xff000000u32; let mut width=1.0; let mut size=14.0; let mut flags=1;
   if let Some(src)=a.get(1).and_then(Value::as_object){
    color=e.get_object_field(src,"mColor")?.as_int() as u32;
    width=e.get_object_field(src,"mStrokeWidth")?.as_float();
    size=e.get_object_field(src,"mTextSize")?.as_float();
    flags=e.get_object_field(src,"mFlags")?.as_int();
   }else if a.len()>1{flags=int(a,1,0);}
   for (k,v) in [
    ("mColor",Value::Int(color as i32)),("mAlpha",Value::Int((color>>24) as i32)),
    ("mStrokeWidth",Value::Float(width)),("mTextSize",Value::Float(size)),
    ("mFlags",Value::Int(flags)),("mAntiAlias",flag(flags&1!=0)),
    ("mDither",flag(flags&4!=0)),("mFilterBitmap",flag(flags&2!=0)),
    ("mStyle",Value::Int(0)),("mStrokeMiter",Value::Float(4.0)),
    ("mFakeBoldText",Value::Int(0)),("mUnderlineText",Value::Int(0)),
    ("mStrikeThruText",Value::Int(0)),("mSubpixelText",Value::Int(0)),
    ("mLinearText",Value::Int(0)),("mTypeface",Value::Null),
    ("mStyleObject",Value::Null),("mTextAlignObject",Value::Null),
    ("mStrokeCapObject",Value::Null),("mStrokeJoinObject",Value::Null)
   ]{e.set_object_field(p,k,v)?;}
   Ok(None)
  });
 }
 j.register("Landroid/graphics/Paint;","setColor","(I)V",|e,a|{let p=id(a)?;let c=int(a,1,0xff000000u32 as i32);e.set_object_field(p,"mColor",Value::Int(c))?;e.set_object_field(p,"mAlpha",Value::Int(((c as u32)>>24) as i32))?;Ok(None)});
 j.register("Landroid/graphics/Paint;","getColor","()I",|e,a|Ok(Some(e.get_object_field(id(a)?,"mColor")?)));
 j.register("Landroid/graphics/Paint;","setAlpha","(I)V",|e,a|{let p=id(a)?;let alpha=int(a,1,255).clamp(0,255);let c=e.get_object_field(p,"mColor")?.as_int() as u32;let next=((alpha as u32)<<24)|(c&0xffffff);e.set_object_field(p,"mColor",Value::Int(next as i32))?;e.set_object_field(p,"mAlpha",Value::Int(alpha))?;Ok(None)});
 j.register("Landroid/graphics/Paint;","getAlpha","()I",|e,a|Ok(Some(e.get_object_field(id(a)?,"mAlpha")?)));
 j.register("Landroid/graphics/Paint;","setARGB","(IIII)V",|e,a|{let p=id(a)?;let c=((int(a,1,255).clamp(0,255) as u32)<<24)|((int(a,2,0).clamp(0,255) as u32)<<16)|((int(a,3,0).clamp(0,255) as u32)<<8)|(int(a,4,0).clamp(0,255) as u32);e.set_object_field(p,"mColor",Value::Int(c as i32))?;e.set_object_field(p,"mAlpha",Value::Int((c>>24) as i32))?;Ok(None)});
 for (set,get,field) in [("setStrokeWidth","getStrokeWidth","mStrokeWidth"),("setTextSize","getTextSize","mTextSize"),("setStrokeMiter","getStrokeMiter","mStrokeMiter")]{
  j.register("Landroid/graphics/Paint;",set,"(F)V",move|e,a|{let mut v=flt(a,1,0.0);if field=="mStrokeWidth"{v=v.max(0.0);}e.set_object_field(id(a)?,field,Value::Float(v))?;Ok(None)});
  j.register("Landroid/graphics/Paint;",get,"()F",move|e,a|Ok(Some(e.get_object_field(id(a)?,field)?)));
 }
 for (set,get,field) in [("setAntiAlias","isAntiAlias","mAntiAlias"),("setDither","isDither","mDither"),("setFilterBitmap","isFilterBitmap","mFilterBitmap"),("setFakeBoldText","isFakeBoldText","mFakeBoldText"),("setUnderlineText","isUnderlineText","mUnderlineText"),("setStrikeThruText","isStrikeThruText","mStrikeThruText"),("setSubpixelText","isSubpixelText","mSubpixelText"),("setLinearText","isLinearText","mLinearText")]{
  j.register("Landroid/graphics/Paint;",set,"(Z)V",move|e,a|{e.set_object_field(id(a)?,field,flag(int(a,1,0)!=0))?;Ok(None)});
  j.register("Landroid/graphics/Paint;",get,"()Z",move|e,a|Ok(Some(e.get_object_field(id(a)?,field)?)));
 }
 j.register("Landroid/graphics/Paint;","setFlags","(I)V",|e,a|{let p=id(a)?;let f=int(a,1,0);e.set_object_field(p,"mFlags",Value::Int(f))?;e.set_object_field(p,"mAntiAlias",flag(f&1!=0))?;e.set_object_field(p,"mFilterBitmap",flag(f&2!=0))?;e.set_object_field(p,"mDither",flag(f&4!=0))?;Ok(None)});
 j.register("Landroid/graphics/Paint;","getFlags","()I",|e,a|Ok(Some(e.get_object_field(id(a)?,"mFlags")?)));
 for (set,get,field,proto,ret) in [
  ("setStyle","getStyle","mStyleObject","(Landroid/graphics/Paint$Style;)V","()Landroid/graphics/Paint$Style;"),
  ("setTypeface","getTypeface","mTypeface","(Landroid/graphics/Typeface;)V","()Landroid/graphics/Typeface;"),
  ("setTextAlign","getTextAlign","mTextAlignObject","(Landroid/graphics/Paint$Align;)V","()Landroid/graphics/Paint$Align;"),
  ("setStrokeCap","getStrokeCap","mStrokeCapObject","(Landroid/graphics/Paint$Cap;)V","()Landroid/graphics/Paint$Cap;"),
  ("setStrokeJoin","getStrokeJoin","mStrokeJoinObject","(Landroid/graphics/Paint$Join;)V","()Landroid/graphics/Paint$Join;")
 ]{
  j.register("Landroid/graphics/Paint;",set,proto,move|e,a|{e.set_object_field(id(a)?,field,a.get(1).copied().unwrap_or(Value::Null))?;Ok(None)});
  j.register("Landroid/graphics/Paint;",get,ret,move|e,a|Ok(Some(e.get_object_field(id(a)?,field)?)));
 }
 // Android's Paint.setTypeface returns the previous Typeface. The void
 // descriptor above is retained as a compatibility alias, but ART resolves
 // the platform method using this exact non-void descriptor.
 j.register("Landroid/graphics/Paint;","setTypeface","(Landroid/graphics/Typeface;)Landroid/graphics/Typeface;",|e,a|{
  let p=id(a)?;
  let previous=e.get_object_field(p,"mTypeface")?;
  let next=a.get(1).copied().unwrap_or(Value::Null);
  e.set_object_field(p,"mTypeface",next)?;
  Ok(Some(previous))
 });
 // measureText(String/CharSequence/[CII) all share the runtime-wide advance
 // table (crate::font_metrics) so text laid out through measurement lands
 // exactly where Canvas.drawText paints it.
 for proto in [
  "(Ljava/lang/String;)F",
  "(Ljava/lang/CharSequence;)F",
  "(Ljava/lang/String;II)F",
  "(Ljava/lang/CharSequence;II)F",
 ] {
  j.register("Landroid/graphics/Paint;","measureText",proto,|e,a|{
   let p=id(a)?;
   let s=measure_source(e,a)?;
   let size=e.get_object_field(p,"mTextSize")?.as_float();
   Ok(Some(Value::Float(crate::font_metrics::text_width(&s,size))))
  });
 }
 j.register("Landroid/graphics/Paint;","measureText","([CII)F",|e,a|{
  let p=id(a)?;
  let units=char_units(e,a.get(1).copied().unwrap_or(Value::Null))?;
  let start=int(a,2,0) as usize;
  let end=int(a,3,units.len() as i32) as usize;
  if end<start||end>units.len(){return Err(format!("java.lang.IndexOutOfBoundsException: measureText [{}, {}) of {}",start,end,units.len()));}
  let s=units[start..end].iter().map(|u|char::from_u32(*u as u32).unwrap_or('\u{FFFD}')).collect::<String>();
  let size=e.get_object_field(p,"mTextSize")?.as_float();
  Ok(Some(Value::Float(crate::font_metrics::text_width(&s,size))))
 });
 // Paint.getFontMetrics(Paint$FontMetrics) fills the classic four-field
 // metrics object used by apps that vertically center strings by
 // (ascent + descent) / 2.
 j.register("Landroid/graphics/Paint;","getFontMetrics","(Landroid/graphics/Paint$FontMetrics;)F",|e,a|{
  let p=id(a)?;
  let size=e.get_object_field(p,"mTextSize")?.as_float().max(0.0);
  let metrics=a.get(1).and_then(Value::as_object).filter(|v|*v!=0).ok_or("getFontMetrics FontMetrics is null")?;
  for (field,value) in [
   ("top",Value::Float(crate::font_metrics::ratios::ASCENT*size)),
   ("ascent",Value::Float(crate::font_metrics::ratios::ASCENT*size)),
   ("descent",Value::Float(crate::font_metrics::ratios::DESCENT*size)),
   ("bottom",Value::Float(crate::font_metrics::ratios::DESCENT*size)),
   ("leading",Value::Float(crate::font_metrics::ratios::LEADING*size)),
  ]{e.set_object_field(metrics,field,value)?;}
  Ok(Some(Value::Float(crate::font_metrics::ratios::LINE_HEIGHT*size)))
 });
 j.register("Landroid/graphics/Paint;","getFontMetricsInt","(Landroid/graphics/Paint$FontMetricsInt;)I",|e,a|{
  let p=id(a)?;
  let size=e.get_object_field(p,"mTextSize")?.as_float().max(0.0);
  let metrics=a.get(1).and_then(Value::as_object).filter(|v|*v!=0).ok_or("getFontMetricsInt FontMetricsInt is null")?;
  for (field,value) in [
   ("top",Value::Int((crate::font_metrics::ratios::ASCENT*size) as i32)),
   ("ascent",Value::Int((crate::font_metrics::ratios::ASCENT*size) as i32)),
   ("descent",Value::Int((crate::font_metrics::ratios::DESCENT*size) as i32)),
   ("bottom",Value::Int((crate::font_metrics::ratios::DESCENT*size) as i32)),
   ("leading",Value::Int((crate::font_metrics::ratios::LEADING*size) as i32)),
  ]{e.set_object_field(metrics,field,value)?;}
  Ok(Some(Value::Int((crate::font_metrics::ratios::LINE_HEIGHT*size) as i32)))
 });
 // Paint.getTextBounds(String,int,int,Rect) reports the ink extent of the
 // measured slice; width is the shared advance, height the line box.
 j.register("Landroid/graphics/Paint;","getTextBounds","(Ljava/lang/String;IILandroid/graphics/Rect;)V",|e,a|{
  let p=id(a)?;
  let s=measure_source(e,a)?;
  let start=int(a,2,0) as usize;
  let end=int(a,3,s.chars().count() as i32) as usize;
  if end<start||end>s.chars().count(){return Err(format!("java.lang.IndexOutOfBoundsException: getTextBounds [{}, {}) of {}",start,end,s.chars().count()));}
  let slice:String=s.chars().skip(start).take(end-start).collect();
  let size=e.get_object_field(p,"mTextSize")?.as_float();
  let rect=a.get(4).and_then(Value::as_object).filter(|v|*v!=0).ok_or("getTextBounds Rect is null")?;
  let width=crate::font_metrics::text_width(&slice,size);
  let ascent=crate::font_metrics::ratios::ASCENT*size;
  let descent=crate::font_metrics::ratios::DESCENT*size;
  for (field,value) in [
   ("left",Value::Int(0)),("top",Value::Int(ascent as i32)),
   ("right",Value::Int(width as i32)),("bottom",Value::Int(descent as i32)),
  ]{e.set_object_field(rect,field,value)?;}
  Ok(None)
 });
 for (name, factor) in [("ascent", -0.8f32), ("descent", 0.2f32)] {
  j.register("Landroid/graphics/Paint;", name, "()F", move |e,a| {
   let size=e.get_object_field(id(a)?,"mTextSize")?.as_float();
   Ok(Some(Value::Float(size.max(0.0)*factor)))
  });
 }
}
#[cfg(test)] mod tests{
 use super::*;use crate::heap::ManagedHeap;use crate::jni::JniEnv;
 fn call(r:&JniNativeRegistry,h:&mut ManagedHeap,n:&str,p:&str,a:&[Value])->Option<Value>{let f=r.find("Landroid/graphics/Paint;",n,p).unwrap().clone();f(&mut JniEnv::new(h),a).unwrap()}
 #[test]fn constructor_and_color_roundtrip(){let mut r=JniNativeRegistry::new();register(&mut r);let mut h=ManagedHeap::default();let p=h.allocate_instance("Landroid/graphics/Paint;").unwrap();call(&r,&mut h,"<init>","()V",&[Value::Object(p)]);assert_eq!(h.get_instance_field(p,"mColor").unwrap(),Value::Int(0xff000000u32 as i32));call(&r,&mut h,"setColor","(I)V",&[Value::Object(p),Value::Int(0xff123456u32 as i32)]);call(&r,&mut h,"setAlpha","(I)V",&[Value::Object(p),Value::Int(128)]);assert_eq!(call(&r,&mut h,"getColor","()I",&[Value::Object(p)]),Some(Value::Int(0x80123456u32 as i32)));}
 #[test]fn set_typeface_matches_android_return_signature_and_returns_previous(){
  let mut r=JniNativeRegistry::new();register(&mut r);let mut h=ManagedHeap::default();
  let p=h.allocate_instance("Landroid/graphics/Paint;").unwrap();
  let first=h.allocate_instance("Landroid/graphics/Typeface;").unwrap();
  let second=h.allocate_instance("Landroid/graphics/Typeface;").unwrap();
  call(&r,&mut h,"<init>","()V",&[Value::Object(p)]);
  let set=r.find("Landroid/graphics/Paint;","setTypeface","(Landroid/graphics/Typeface;)Landroid/graphics/Typeface;").unwrap().clone();
  assert_eq!(set(&mut JniEnv::new(&mut h),&[Value::Object(p),Value::Object(first)]).unwrap(),Some(Value::Null));
  assert_eq!(h.get_instance_field(p,"mTypeface").unwrap(),Value::Object(first));
  assert_eq!(set(&mut JniEnv::new(&mut h),&[Value::Object(p),Value::Object(second)]).unwrap(),Some(Value::Object(first)));
  assert_eq!(h.get_instance_field(p,"mTypeface").unwrap(),Value::Object(second));
 }
 #[test]fn flags_text_size_and_measurement(){let mut r=JniNativeRegistry::new();register(&mut r);let mut h=ManagedHeap::default();let p=h.allocate_instance("Landroid/graphics/Paint;").unwrap();let t=h.allocate_string("Stride").unwrap();call(&r,&mut h,"<init>","()V",&[Value::Object(p)]);call(&r,&mut h,"setTextSize","(F)V",&[Value::Object(p),Value::Float(20.0)]);call(&r,&mut h,"setAntiAlias","(Z)V",&[Value::Object(p),Value::Int(0)]);assert_eq!(call(&r,&mut h,"isAntiAlias","()Z",&[Value::Object(p)]),Some(Value::Int(0)));let measured=call(&r,&mut h,"measureText","(Ljava/lang/String;)F",&[Value::Object(p),Value::Object(t)]);
  match measured{Some(Value::Float(width))=>assert!((width-52.8).abs()<0.01,"Stride at 20px should measure ~52.8, got {}",width),other=>panic!("measureText failed: {:?}",other)}}
}
pub(crate) fn register_core_paint_methods(j:&mut JniNativeRegistry){register(j);}
