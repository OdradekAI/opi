# schema · 验证与工具参数转换

固定源码 `ef4a1cfcca62b77ad3558337ff3e1c7f6beeadfe`，包版本 1.6.1。文中行号从 1 开始，以 Pi 源码根为准。

`packages/schema/src/index.ts` 导出 schema builder、静态类型、compile、Validator、CoercingValidator 及相等比较。可选 formats 经子路径导入。manifest 未声明生产依赖，TypeBox、Ajv 等列为开发依赖；格式实现与移植代码的许可线索见包内 THIRD_PARTY_NOTICES。实现采用闭包编译。默认 draft 为 2020-12，可指定 7；未提供格式函数时 format 作注解，外部引用映射由 schemas 传入。详见 `packages/schema/src/types.ts:12–30`。

## 两条调用路径

`src/validator.ts:19–53,64–103` 编译得到可独立调用的 check。严格 validate 成功时返回原值，失败时按需创建解释器，错误是 path/keyword/message 三元组。启用 coerce 时仍可调用严格 validate，只有 parse 先转换再检查；首次转换才建 Coercer。遇到动态作用域重编译标记时改建支持动态引用的 Compiler，其他编译错误照常抛出。

`src/coerce.ts:5–18,350–408,437–463,560–585` 定义转换顺序。先删除可选且拒绝 null 的属性，再按 TypeBox 的转换规则处理，最后按 type 做原始类型转换。类型转换阶段对对象、数组按需复制，只复制发生改变的路径。以 required 字符串 b 和 optional 字符串 a 为例，输入两者都为 null，parse 结果仅 b 且其值为字面字符串 `"null"`。必需 number 接受空字符串并转 0；`"42.1"` 在 integer 测试中转 42。与此相邻的 optional $ref 可能允许 null，不能逐个字段用 null→缺失的通用规则。测试预期见 `test/coerce.test.ts:161–189,315–333`。

`packages/ai/src/utils/validation.ts:13–27,54–68` 按工具 schema 采用 formats、coerce=true、unresolvedRefs=reject。输入含 argumentsError 时先报错；否则克隆参数保护 transcript，再解析。错误 JSON Pointer 在模型可见消息中成为点分路径，根显示 root。层级 schema、原始工具调用与实际交给工具的值属于三个不同对象。

## 移植和核验状态

`schema.coercion.optional-null` 对比严格结果、转换结果与原对象。Rust 需区分缺失、显式 null、合法 JSON 数值、JS 扩展输入、编译失败与数据验证失败。1.5.1 CHANGELOG:13–22 将严格 validate、JS 特有类型、TypeBox 互操作列为已交付；其中提到的性能比例是作者测量。对官方 suite fixture、IDNA/格式、递归 $ref、unevaluated 族和解释器逐关键词的一致性仍待审读。
