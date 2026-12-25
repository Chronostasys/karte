# Karte Canonical Syntax Guide (1-Page Reference for Humans & AI Agents)

> **Rule of thumb:** Always write the **canonical** form shown below. Avoid legacy/deprecated spellings.

## 1. Primitive Types & Literals

| Type | Meaning | Literals / Examples |
|---|---|---|
| `number` / `i64` | 64-bit signed integer (`i8`/`i16`/`i32`/`i64`, `u8`..`u64`, `usize`) | `0`, `42`, `-7`, `0xff`, `0b1010`, `'A'` |
| `f64` / `f32` | IEEE-754 float (`f16`/`bf16` for GPU) | `3.14`, `-0.5`, `1.5e-3`, `3.14 as f32` |
| `bool` | Native boolean | `true`, `false` |
| `string` | UTF-8 string | `"hello\n"`, `"count=" + 42` |
| `()` / `unit` | Unit value / void return | `()` |
| `never` / `!` | Bottom type (diverging / aborting ops) | `perform Fail.raise("err")` |
| `[T]` / `(T1, T2)` / `&T` | Array, Tuple, Reference | `[1, 2, 3]`, `(10, "ok")`, `&x`, `*p` |

Numeric casts use explicit `as`: `x as f64`, `y as f32`, `z as number`. Mixed `f64 + number` without `as` is a type error.

## 2. Bindings, Mutability & Destructuring

```karte
let x = 10;                  // immutable binding (type inferred)
let y: f64 = 1.5;            // explicit type annotation
let mut acc = 0;             // canonical mutable binding
acc = acc + 1;               // update in place (do NOT write `let acc = ...` inside loops!)
let (a, b) = (1, "two");     // tuple destructuring (`_` ignores an element)
let Point { x, y } = p;      // struct destructuring
```

## 3. Functions, Explicit Generics & Closures

```karte
fn add(a: number, b: number) -> number {
    a + b
}

fn id<T>(x: T) -> T { x }                      // explicit generic function (HM let-polymorphism)
fn first<A, B>(a: A, _b: B) -> A { a }         // multiple type parameters
let inc = |n: number| -> number { n + 1 };     // closure
let f: fn(number) -> number = add;             // function type
```

- **Method / UFCS vs Field Call:** `obj.method(arg)` desugars to `method(obj, arg)`. To call a function stored in a struct field, parenthesize the field access: `(holder.cb)(42)`.
- **Nested Generics:** `Box<Option<number>>` and `Wrap<Box<Option<number>>>` parse without spaces between `>>`.

## 4. Control Flow (No Trailing `;` Required After Block Expressions)

```karte
if cond {
    do_a();
} else {
    do_b();
}

if let Some(v) = opt {        // 1-arm `if let` desugars to exhaustive `match` returning `()`
    print(v);
}

while i < 10 {
    i = i + 1;
    if i == 5 { break; }
}

for i in 0..10 { sum = sum + i; }      // `0..=10` for inclusive range
for item in arr { print(item); }

match value {
    Some(x) if x > 0 => x,
    Some(_) => 0,
    None => -1,
}
```

- `break` / `continue` are valid only directly inside `while` / `for` (not across nested `fn`/lambda boundaries).
- `return expr;` is validated against the enclosing function's return type.

## 5. Algebraic Data Types (`struct` & `enum`)

```karte
pub struct Box<T> {
    value: T,
}

pub enum Result<T, E> {
    Ok(T),
    Err(E),
}
```

## 6. One-Shot Algebraic Effect System (`effect` / `perform` / `handle` / `with`)

Effects are **strictly one-shot**: a handler arm may invoke `resume(...)` **at most once** along any control-flow path (never twice sequentially, never in a loop, never captured in a closure).

```karte
effect Ask {
    fn get_config() -> string
}

effect Fail {
    fn raise(msg: string) -> never
}

// Explicit effect row (`with Ask, Fail`) & row polymorphism (`with e`)
fn safe_div(a: number, b: number) -> number with Fail {
    if b == 0 { perform Fail.raise("div by zero") } else { a / b }
}

fn apply(f: fn(number) -> number with e, x: number) -> number with e {
    f(x)
}

fn main() -> number {
    // Tail-resumptive handler (zero-overhead fast path)
    let cfg: string = handle (perform Ask.get_config()) {
        Ask.get_config() => resume("prod")
    };

    // 0-shot aborting handler with optional `return(v)` transform
    let ans: number = handle safe_div(10, 0) {
        Fail.raise(_msg) => -1,
        return(v) => v + 1
    };
    ans
}
```

## 7. GPU Compute Kernels (`kernel fn`)

```karte
kernel fn vec_add(a: Tensor<f32, 1>, b: Tensor<f32, 1>, out: Tensor<f32, 1>, n: i32) {
    let idx = thread_global_id(0);
    if idx < n {
        out[idx] = a[idx] + b[idx];
    }
}
```

- **Purity rule:** Every `kernel fn` MUST have an empty effect row `<>` (no `with` effects, no `perform`, and no calls to effectful functions).

## 8. Modules & Imports

```karte
module math.vec
import std.string::trim
import std.array::*
```
