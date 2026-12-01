# Spec Delta

## REMOVED Requirements

### Requirement: [RIB-01] Finality mark
**Reason**: The capability is replaced by `bitcoin-finality`, which renames
the block and names its two writers.
**Migration**: Use `[FIN-00] The final block` and `[FIN-01] Open`.
`Core::finality_mark()` becomes `Core::btc_final_block()`.

### Requirement: [RIB-02] Fork gate
**Reason**: The gate changes no rule; it moves with the capability.
**Migration**: Use `[FIN-02] Fork gate`.

### Requirement: [RIB-03] Target block
**Reason**: The target loses the zero-estimate exception, which RIB-12 owned.
**Migration**: Use `[FIN-03] Confirmation depth`.

### Requirement: [RIB-04] Trusted call
**Reason**: The call takes the name of the assertion that it carries.
**Migration**: Use `[FIN-04] Trust best chain`.
`check_rootstock_ibd_readiness_trusted()` becomes `trust_best_chain()`.

### Requirement: [RIB-05] The advance
**Reason**: The advance no longer owns its transaction; a submission owns it.
**Migration**: Use `[FIN-05] The advance`.

### Requirement: [RIB-06] Work evidence
**Reason**: The bar gains the margin, so the comparison is against a scaled
estimate.
**Migration**: Use `[FIN-06] Work evidence`.

### Requirement: [RIB-07] The estimate
**Reason**: The estimate keeps its behaviour and moves with the rule.
**Migration**: Use `[FIN-07] The estimate`.

### Requirement: [RIB-08] Estimate switch
**Reason**: The margin covers a hashrate boom and a hashrate bust. The switch
has no case left.
**Migration**: Use `[FIN-08] The margin`. Delete `Estimate`,
`Config::estimate` and `Config::with_estimate()`.

### Requirement: [RIB-09] Recent tip
**Reason**: The decayed margin is the staleness policy. The recency test
repeats no evidence that the bar does not carry.
**Migration**: Use `[FIN-09] Effective clock` and `[FIN-08] The margin`.
Delete `Config::freshness` and `Config::with_freshness()`.

### Requirement: [RIB-10] Effective clock
**Reason**: The clock rule changes only its writer.
**Migration**: Use `[FIN-09] Effective clock`.

### Requirement: [RIB-11] Automatic call
**Reason**: The automatic advance runs inside a header submission and reports
no reason.
**Migration**: Use `[FIN-10] The automatic advance`. Delete
`check_rootstock_ibd_readiness()`, `Readiness` and `Reason`.

### Requirement: [RIB-12] Zero-estimate target
**Reason**: A zero bar now means that the depth alone decides, so the clock
anchor has no work. The margin keeps the production estimate above zero.
**Migration**: Use `[FIN-03] Confirmation depth` and
`[FIN-06] Work evidence`.
