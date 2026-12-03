# Template policy: what goes into your blocks

When the pool finds a block, the transactions in it are the ones your node
put in the template. The template policy lets you narrow that set. It can
leave out transactions that carry data or tokens (inscriptions, large
OP_RETURN outputs, Runes, Stamps and similar) so the blocks you mine carry
payments.

It is **experimental** in 1.1 and **off by default**. Its config keys,
metrics and `/stats` fields may change in a minor release. If you leave it
off, nothing about your templates or blocks changes.

This page covers why you might turn it on, why you might leave it off, and
what it does when you do. The design and its test results are in the
[design document](design/template-policy.md).

## Why you might want it

**Your block, your choice.** A solo miner decides what its own blocks carry.
If you consider data and token transactions a misuse of block space, the
policy lets you act on that in the one place you have a say.

**The rules without the node.** Until now the way to do this was to run
Bitcoin Knots, which filters these transactions before they reach the
mempool. The policy implements the Knots rules in the pool, with the same
meanings and defaults, so it works behind Bitcoin Core too. You can run the
node you trust for consensus and keep the filtering you want for your blocks.

**You can look before you leap.** Observe mode checks every template and
reports what the rules would decline and what those transactions pay,
without changing anything. It shows you the cost on your own node before you
commit to it.

## Why you might leave it off

**It costs fees.** Declined transactions pay fees too. The node fills their
space with the next-best transactions, which usually pay less. Measured on
mainnet:

| Rules | Weight declined | Fees declined (upper bound) |
|---|---|---|
| Knots 29.3 defaults | 6.4% | 2.0% |
| Strict (42-byte OP_RETURN cap, tokens rejected) | 39.7% | 7.9% |

Those figures are over 2,016 blocks (973,069 to 975,084). The fee column is
what the declined transactions paid, before the refill, so the real cost is
lower: when enforce mode started on the developer's pool with every rule at
its strictest, the measured cost was about 6%. The block subsidy is the bulk of a block
reward, and the subsidy is untouched.

**It does not stop these transactions.** Other miners still mine them, and
your node still relays them in the normal case. The policy is aimed at
what your blocks carry. If you want to stop relaying them as well, that is
the node's job (Knots does it).

**It reaches beyond the pool.** Enforce mode works by giving each declined
transaction a large negative fee delta on your node
(`prioritisetransaction`). Deltas apply to the whole node, so anything else
that builds blocks from it gets the same filter. Software that reads
modified fees sees them too: a local mempool explorer keeps showing the
declined transactions in its projected blocks, and its block audit would
call them censored when your block leaves them out. With tens of thousands
of deltas active, such tools also use more memory.

Your wallet's view of fees is unchanged. A wallet connected through electrs,
such as Sparrow, gets mempool fees and the fee-rate chart from the real fees
the transactions pay (electrs reads the node's base fee, not the
delta-adjusted one; checked on electrs 0.10.9). That is also how the rest of
the network sees them, so it is still the right guide to what to pay.

**It touches relay at the edges.** The deltas change how your node treats
these transactions in its own mempool, so while enforce mode is on your
node filters a little at relay too:

- When the mempool is full, your node evicts deprioritised transactions
  (and anything spending them) first, and no longer relays them.
- For up to a minute after one leaves the mempool, until the pool cancels
  its delta, your node refuses a rebroadcast of it.
- When another miner's block contains a transaction your node evicted, your
  node fetches it from the peer before it can accept the block. That adds
  one round trip before you see the new tip.

The effect is small and mostly shows under mempool pressure. Turning the
policy off removes it at the next start.

**Some rules catch real payments.** These Knots defaults decline a few
payment types along with the data they target:

- bare multisig and bare pay-to-pubkey outputs, older payment forms that
  some people still use (Stamps also uses bare multisig to carry data).
  Only creating these outputs is declined: spending coins you already hold
  in them is not affected;
- witnesses over 1,650 bytes, which a spend from a large multisig can
  exceed;
- more than one OP_RETURN output;
- `nLockTime` exactly 21, the CAT-21 marker.

Each is one line in `config.toml` if you want it relaxed.

**It is new.** It ran in observe mode, then in enforce mode on the
developer's mainnet pool, and every change is tested against regtest
Bitcoin Core and Knots nodes. It has not yet been through a block found with
it on.

## When in doubt, it includes

The policy exists to keep out transactions that carry data, and it must
never keep out a payment to do so. Where it cannot be sure, it includes:

- A transaction it cannot fetch or decode gets no delta.
- When it has to guess which script an input runs and the guess does not
  parse, it counts no data and the transaction passes.
- When a new block arrives and the node's next template still holds a
  declined transaction (its delta was not set yet), the pool mines that
  template as it is, payments and all, and fetches a clean one a few seconds
  later. Miners always have work, and every job pays your address.
- When the template at the same block still holds a declined transaction,
  the pool keeps miners on their current job while the delta takes effect,
  for at most 30 seconds. After that it mines the template as it is, so
  miners never go long without a fresh job.
- A transaction the node refuses a delta for stays eligible for its
  templates. Bitcoin Core refuses one for a transaction with dust outputs.
  The dashboard and `/stats` count these as `deltas_refused_total`.
- If you loosen a rule and restart, transactions the new rules accept lose
  their delta.
- If the node ignores the deltas, the pool stops enforcing, cancels them and
  says so on the dashboard. It mines the node's templates as they are.

So a declined transaction can occasionally reach one of your blocks. The
dashboard counts these as "mined dirty". That is the intended trade.

## How it works

The pool reads the node's template, checks each transaction against the
rules, and in enforce mode asks the node to skip the ones it declines. The
node's own block builder then leaves them out and fills the space. The pool
never edits a template and never adds a transaction the node refused, and
nothing it does sits between a found block and `submitblock`.

| Mode | What happens |
|---|---|
| `off` | Nothing. The default. |
| `observe` | Every template is checked and the result reported: metrics, a log line, the dashboard tile. Templates and blocks are unchanged. |
| `enforce` | Declined transactions get a fee delta on the node, so its templates leave them out. |

## Turning it on

Start with observe mode for a few days:

```toml
[template_policy]
mode = "observe"
```

The rules use Knots' defaults unless you set them. The annotated list is in
[`config.toml.example`](../config.toml.example). Watch the Template policy
tile on the dashboard: it shows what would be declined and what it pays.

When you are ready to enforce:

```toml
[zmq]
poll_fallback = true                             # required
rawtx_endpoint = "tcp://127.0.0.1:28333"         # recommended: catches arrivals early

[template_policy]
mode = "enforce"
```

The node needs `zmqpubrawtx` on the same address for the `rawtx` feed. On
Knots or Roots, also set `blockprioritysize=0` on the node: their coin-age
priority area ignores fee deltas, and the pool stops enforcing when it sees
that.

To turn it off, set `mode = "off"` and restart. The pool cancels every delta
it set when it starts, so the node is left as it was.
