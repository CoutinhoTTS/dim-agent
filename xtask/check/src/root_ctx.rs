use crate::literal_main::{
    expr_attributes, impl_item_attributes, item_attributes, sources, stmt_attributes, test_only,
    trait_item_attributes,
};
use std::{collections::BTreeSet, error::Error, fs, path::Path};
use syn::visit::Visit;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const ROOT_METHODS: [&str; 3] = ["root", "root_with", "root_with_sink"];

const ALLOWED_ROOT_OWNERS: [&str; 9] = [
    "crates/dim-agent-runtime/src/testing.rs",
    "crates/dim-app-server/src/endpoint.rs",
    "crates/dim-app-server/src/lib.rs",
    "crates/dim-app-server/src/storage/prompt_migration.rs",
    "crates/dim-cli/src/lib.rs",
    "crates/dim-cli/src/migration_command.rs",
    "crates/dim-cli/src/session_host.rs",
    "crates/dim-oauth/src/remote_host.rs",
    "crates/dim-terminal-transport/src/main.rs",
];

pub fn check(root: &Path) -> Result<()> {
    check_with_allowlist(root, &ALLOWED_ROOT_OWNERS)
}

fn check_with_allowlist(root: &Path, allowed: &[&str]) -> Result<()> {
    let files = sources(root);
    let mut parsed = Vec::with_capacity(files.len());
    let mut test_submodules = BTreeSet::new();

    for path in files {
        let text = fs::read_to_string(&path)?;
        let file = relative(root, &path);
        let ast = syn::parse_file(&text).map_err(|error| {
            format!("{file}: the root-ctx rule cannot parse this source: {error}")
        })?;
        collect_test_submodules(root, &path, &ast, &mut test_submodules);
        parsed.push((file, text, ast));
    }

    let mut errors = Vec::new();
    let mut matched_allowed = BTreeSet::new();
    let mut allowed_calls = 0usize;

    for (file, text, ast) in &parsed {
        if test_submodules.contains(file) {
            continue;
        }
        let mut visitor = RootCallVisitor::default();
        visitor.visit_file(ast);
        if visitor.calls.is_empty() {
            continue;
        }
        if allowed.contains(&file.as_str()) {
            matched_allowed.insert(file.as_str());
            allowed_calls += visitor.calls.len();
            continue;
        }
        for (offset, method) in visitor.calls {
            let line = line_at(text, offset);
            errors.push(format!(
                "{file}:{line}: creating a Rutis root context (`Ctx::{method}`) spawns an \
                 immortal driver task until `shutdown().await`; reuse an enclosing `Ctx` or pass \
                 a `CancellationToken` to `FileStorage::*_with_cancel` / \
                 `PluginFiles::*_with_cancel` instead"
            ));
        }
    }

    for entry in allowed {
        if !matched_allowed.contains(entry) {
            errors.push(format!(
                "{entry}: listed in ALLOWED_ROOT_OWNERS in xtask/check/src/root_ctx.rs, \
                 but contains no production `Ctx::root*` call"
            ));
        }
    }

    if errors.is_empty() {
        println!(
            "root ctx passed ({allowed_calls} calls in {} runtime owners)",
            matched_allowed.len()
        );
        Ok(())
    } else {
        Err(errors.join("\n").into())
    }
}

fn line_at(text: &str, offset: usize) -> usize {
    debug_assert!(text.is_char_boundary(offset));
    text[..offset].matches('\n').count() + 1
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn collect_test_submodules(
    root: &Path,
    file: &Path,
    ast: &syn::File,
    excluded: &mut BTreeSet<String>,
) {
    let parent = file.parent().unwrap_or(root);
    let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let is_mod_root = matches!(stem, "lib" | "main" | "mod");
    let nested_dir = if is_mod_root {
        parent.to_path_buf()
    } else {
        parent.join(stem)
    };
    for item in &ast.items {
        let syn::Item::Mod(module) = item else {
            continue;
        };
        if module.content.is_some() || !test_only(&module.attrs) {
            continue;
        }
        if let Some(explicit) = explicit_path(&module.attrs) {
            let target = parent.join(explicit);
            excluded.insert(relative(root, &target));
            continue;
        }
        let name = module.ident.to_string();
        for candidate in [
            nested_dir.join(format!("{name}.rs")),
            nested_dir.join(&name).join("mod.rs"),
        ] {
            if candidate.is_file() {
                excluded.insert(relative(root, &candidate));
            }
        }
    }
}

fn explicit_path(attributes: &[syn::Attribute]) -> Option<String> {
    attributes.iter().find_map(|attribute| {
        if !attribute.path().is_ident("path") {
            return None;
        }
        let syn::Meta::NameValue(value) = &attribute.meta else {
            return None;
        };
        let syn::Expr::Lit(literal) = &value.value else {
            return None;
        };
        let syn::Lit::Str(path) = &literal.lit else {
            return None;
        };
        Some(path.value())
    })
}

#[derive(Default)]
struct RootCallVisitor {
    calls: Vec<(usize, String)>,
    gated: bool,
}

fn gated(
    this: &mut RootCallVisitor,
    attributes: &[syn::Attribute],
    inner: impl FnOnce(&mut RootCallVisitor, bool),
) {
    let outer = this.gated;
    this.gated = outer || test_only(attributes);
    inner(this, this.gated);
    this.gated = outer;
}

impl<'ast> Visit<'ast> for RootCallVisitor {
    fn visit_file(&mut self, node: &'ast syn::File) {
        gated(self, &node.attrs, |this, gated| {
            if !gated {
                syn::visit::visit_file(this, node);
            }
        });
    }

    fn visit_item(&mut self, node: &'ast syn::Item) {
        gated(self, item_attributes(node), |this, gated| {
            if !gated {
                syn::visit::visit_item(this, node);
            }
        });
    }

    fn visit_impl_item(&mut self, node: &'ast syn::ImplItem) {
        gated(self, impl_item_attributes(node), |this, gated| {
            if !gated {
                syn::visit::visit_impl_item(this, node);
            }
        });
    }

    fn visit_trait_item(&mut self, node: &'ast syn::TraitItem) {
        gated(self, trait_item_attributes(node), |this, gated| {
            if !gated {
                syn::visit::visit_trait_item(this, node);
            }
        });
    }

    fn visit_stmt(&mut self, node: &'ast syn::Stmt) {
        gated(self, stmt_attributes(node), |this, gated| {
            if !gated {
                syn::visit::visit_stmt(this, node);
            }
        });
    }

    fn visit_expr(&mut self, node: &'ast syn::Expr) {
        gated(self, expr_attributes(node), |this, gated| {
            if !gated {
                syn::visit::visit_expr(this, node);
            }
        });
    }

    fn visit_expr_path(&mut self, node: &'ast syn::ExprPath) {
        if !self.gated
            && let Some((offset, method)) = root_call(&node.path)
        {
            self.calls.push((offset, method));
        }
        syn::visit::visit_expr_path(self, node);
    }

    fn visit_attribute(&mut self, _: &'ast syn::Attribute) {}
}

fn root_call(path: &syn::Path) -> Option<(usize, String)> {
    let count = path.segments.len();
    if count < 2 {
        return None;
    }
    let owner = &path.segments[count - 2].ident;
    let method = &path.segments[count - 1].ident;
    let method_name = method.to_string();
    if owner == "Ctx" && ROOT_METHODS.contains(&method_name.as_str()) {
        Some((method.span().byte_range().start, method_name))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tree(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("dim-xtask-root-ctx-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (path, text) in files {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        root
    }

    #[test]
    fn production_root_ctx_calls_are_refused() {
        let root = tree(
            "refused",
            &[(
                "crates/example/src/lib.rs",
                "fn read() {\n    let _ = rutis::Ctx::root();\n    let _ = Ctx::root_with(h);\n}\n",
            )],
        );
        let error = check_with_allowlist(&root, &[]).unwrap_err().to_string();
        fs::remove_dir_all(&root).unwrap();
        assert!(error.contains("crates/example/src/lib.rs:2:"), "{error}");
        assert!(error.contains("crates/example/src/lib.rs:3:"), "{error}");
    }

    #[test]
    fn test_only_modules_and_submodules_are_ignored() {
        let root = tree(
            "tests-ignored",
            &[
                (
                    "crates/example/src/lib.rs",
                    "#[cfg(test)]\nmod helper;\n#[cfg(test)]\n#[path = \"extra_tests.rs\"]\nmod extra;\n#[cfg(test)]\nfn unit() { let _ = Ctx::root(); }\n",
                ),
                (
                    "crates/example/src/helper.rs",
                    "pub fn make() { let _ = Ctx::root(); }\n",
                ),
                (
                    "crates/example/src/extra_tests.rs",
                    "pub fn make() { let _ = Ctx::root_with(h); }\n",
                ),
                (
                    "crates/example/src/tests.rs",
                    "fn make() { let _ = Ctx::root_with_sink(h, s); }\n",
                ),
            ],
        );
        check_with_allowlist(&root, &[]).unwrap();
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn allowlisted_owners_pass_and_stale_entries_fail() {
        let root = tree(
            "allowed",
            &[
                (
                    "crates/example/src/main.rs",
                    "fn boot() { let _ = Ctx::root(); }\n",
                ),
                ("crates/example/src/other.rs", "fn idle() {}\n"),
            ],
        );
        check_with_allowlist(&root, &["crates/example/src/main.rs"]).unwrap();
        let stale = check_with_allowlist(
            &root,
            &["crates/example/src/main.rs", "crates/example/src/other.rs"],
        )
        .unwrap_err()
        .to_string();
        fs::remove_dir_all(&root).unwrap();
        assert!(
            stale.contains("crates/example/src/other.rs: listed in ALLOWED_ROOT_OWNERS"),
            "{stale}"
        );
    }
}
