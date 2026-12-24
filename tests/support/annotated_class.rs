//! Minimal classfiles with annotations, for test class discovery fixtures.

use std::path::Path;

pub const CONCRETE: u16 = 0x0021;
/// Only the unit tests need an abstract class.
#[allow(dead_code)]
pub const ABSTRACT: u16 = 0x0421;

/// A classfile to write below a class directory; names are in internal form and annotations
/// are fully qualified class names.
pub struct TestClassFile<'a> {
    pub name: &'a str,
    pub super_name: &'a str,
    pub access_flags: u16,
    pub annotations: &'a [&'a str],
    /// One method per entry, carrying that annotation.
    pub method_annotations: &'a [&'a str],
}

impl Default for TestClassFile<'_> {
    fn default() -> Self {
        Self {
            name: "",
            super_name: "java/lang/Object",
            access_flags: CONCRETE,
            annotations: &[],
            method_annotations: &[],
        }
    }
}

fn u16_bytes(value: usize) -> [u8; 2] {
    u16::try_from(value)
        .expect("test class values fit in u16")
        .to_be_bytes()
}

#[derive(Default)]
struct ConstantPool {
    bytes: Vec<u8>,
    entries: usize,
}

impl ConstantPool {
    fn utf8(&mut self, value: &str) -> usize {
        self.bytes.push(1);
        self.bytes.extend_from_slice(&u16_bytes(value.len()));
        self.bytes.extend_from_slice(value.as_bytes());
        self.entries += 1;
        self.entries
    }

    fn class(&mut self, name: &str) -> usize {
        let name = self.utf8(name);
        self.bytes.push(7);
        self.bytes.extend_from_slice(&u16_bytes(name));
        self.entries += 1;
        self.entries
    }

    /// The attribute list holding the annotations.
    fn attributes(&mut self, annotations: &[&str]) -> Vec<u8> {
        if annotations.is_empty() {
            return u16_bytes(0).to_vec();
        }
        let mut body = u16_bytes(annotations.len()).to_vec();
        for annotation in annotations {
            let descriptor = format!("L{};", annotation.replace('.', "/"));
            body.extend_from_slice(&u16_bytes(self.utf8(&descriptor)));
            body.extend_from_slice(&u16_bytes(0));
        }
        let mut attributes = u16_bytes(1).to_vec();
        attributes.extend_from_slice(&u16_bytes(self.utf8("RuntimeVisibleAnnotations")));
        attributes.extend_from_slice(&u32::try_from(body.len()).expect("small").to_be_bytes());
        attributes.extend_from_slice(&body);
        attributes
    }
}

impl TestClassFile<'_> {
    fn bytes(&self) -> Vec<u8> {
        let mut pool = ConstantPool::default();
        let this_class = pool.class(self.name);
        let super_class = pool.class(self.super_name);
        let mut methods = u16_bytes(self.method_annotations.len()).to_vec();
        for (index, annotation) in self.method_annotations.iter().enumerate() {
            methods.extend_from_slice(&u16_bytes(0x0001));
            methods.extend_from_slice(&u16_bytes(pool.utf8(&format!("method{index}"))));
            methods.extend_from_slice(&u16_bytes(pool.utf8("()V")));
            methods.extend(pool.attributes(&[annotation]));
        }
        let attributes = pool.attributes(self.annotations);

        let mut bytes = vec![0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 61];
        bytes.extend_from_slice(&u16_bytes(pool.entries + 1));
        bytes.extend(pool.bytes);
        bytes.extend_from_slice(&self.access_flags.to_be_bytes());
        bytes.extend_from_slice(&u16_bytes(this_class));
        bytes.extend_from_slice(&u16_bytes(super_class));
        bytes.extend_from_slice(&u16_bytes(0)); // interfaces
        bytes.extend_from_slice(&u16_bytes(0)); // fields
        bytes.extend(methods);
        bytes.extend(attributes);
        bytes
    }

    pub fn write(&self, directory: &Path) {
        let path = directory.join(format!("{}.class", self.name));
        std::fs::create_dir_all(path.parent().expect("class file has a parent"))
            .expect("create class directory");
        std::fs::write(path, self.bytes()).expect("write class file");
    }
}
