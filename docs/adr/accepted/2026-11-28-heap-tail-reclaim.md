# 决策记录: 释放紧贴 bump 顶端的空闲块时，把内存真的还回去

Status: accepted — `heap_free` 之后调用 `trim_heap_tail()`；可回收尾部 ≥ 64 KiB 时收回 `heap_ptr`、`truncate` 并 `shrink_to_fit`。

## 问题

`heap_alloc` 是「free list 优先、否则从 `heap_ptr` 向上 bump」，`heap_free` 只做两件事：清 `ALLOCATED_FLAG`、把块塞进有序 free list（相邻则合并）。它**不动** `heap_ptr`，也不缩 `heap`：

- `heap_ptr` 停在高水位 → bump 空间被永久记成「已用」；
- `heap` 这个 `Vec` 的容量停在高水位 → 这些字节永远不会还给分配器。

于是「分配 512 KiB → 释放」之后进程仍占着 524,296 字节（= 512 KiB + 8 字节块头）。红测实测：

```
freeing_top_block_returns_memory --- FAILED
  assertion `left == right` failed: 释放顶端块后 bump 指针应收回
    left: 524296
   right: 0
```

在单次 `execute()` 里这最多浪费 `heap_limit`（1 MiB）且随 state 释放；真正的问题在于把 `VmState` 跨调用复用的嵌入式用法（以及 async_vm 把 state 跨 yield 持有）——那里高水位是**永久的**。

## 决策

`heap_free` 末尾调用 `trim_heap_tail()`：

1. free list 按 addr 升序，紧贴 `heap_ptr` 的块必是最后一个。先从尾部倒着数「首尾相接、末端正好等于 `heap_ptr`」的空闲块链，得到可回收字节数；
2. **可回收量 < `HEAP_SHRINK_THRESHOLD`（64 KiB）时直接返回**，行为与改动前逐字节相同；
3. 达标时把这些块从 free list **pop 掉**、把 `heap_ptr` 降到链首、`heap.truncate(heap_ptr)`、`shrink_to_fit()`。

第 3 步「从 free list 摘掉」是正确性要求，不是优化：块被回收后属于 bump 空间，若同时留在 free list，同一段字节会被记两遍，后续两次分配就会重叠（堆破坏）。free list 的块本来就都在 `heap_ptr` 以下，所以摘掉不会丢任何可复用空间 —— 这些字节变成了 bump 空间，语义等价。

## 备选方案

- **无条件回收尾部（不设阈值）**：被否。实测一次性弄红 9 个既有用例（它们用「10 次 alloc/free 循环后堆大小仍为 16/24/72 字节」钉住 free list 复用契约），而且「分配→释放」循环每轮都要 realloc；小块路径的性能与语义都不该为这个问题买单。
- **只降 `heap_ptr`，不 truncate/缩容**：被否。容量仍在 `Vec` 手里，524,296 字节一个都没还给分配器 —— 问题原样存在，只是账变好看。
- **降 `heap_ptr` 但把块留在 free list**：被否。free list 与 bump 空间双重记账，后续分配重叠，直接破坏堆。
- **干脆不修，接受高水位**：被否。`VmState` 跨调用复用时这会变成一个可被反复触发的内存占用放大器。

## 后果

- 大块临时分配（≥64 KiB 尾部）在释放时真的归还；小块行为、free list 契约、既有 12 个用例逐条不变。
- 新增 3 个用例：`freeing_top_block_returns_memory`（红线转绿）、`freeing_middle_block_keeps_bump_pointer`（释放中间块不许动指针）、`alloc_after_tail_trim_reuses_address`（回收后重新分配拿同一地址且读写正常）。
- 一处语义变化：对**已被回收的大块**再次 `heap_free`，读块头会越界，错误码从 `DoubleFree` 变成 `HeapOutOfBounds`。两者都是错误，且只在「释放 ≥64 KiB 尾部块之后又重复释放」这一路径上不同；已在用例注释里写明。
- 64 KiB 阈值 = `heap_limit`（1 MiB）的 1/16，是「够大才值得一次 realloc」与「够小才不误伤小块契约」之间的取舍，常量带注释。
