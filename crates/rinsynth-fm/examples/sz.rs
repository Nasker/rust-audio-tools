fn main() {
    println!("Dx7Engine: {}", std::mem::size_of::<rinsynth_fm::Dx7Engine>());
    println!("FmEngine:  {}", std::mem::size_of::<rinsynth_fm::FmEngine>());
    println!("Dx7Voice:  {}", std::mem::size_of::<rinsynth_fm::Dx7Voice>());
}
