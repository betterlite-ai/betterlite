#!/usr/bin/env bash
name=
kind=lib
incremental=
for ((i = 1; i <= ${#}; i++)); do
  case ${!i} in
    --crate-name)
      next=$((i + 1))
      name=${!next}
      ;;
    --test) kind="test" ;;
    incremental=*) incremental=1 ;;
    *) ;;
  esac
done
# a lint lane passes its own folder, so each lane takes turns as one runner does and an exclusive wait never sits behind another lane
turns=${RUSTC_TURNS_DIR:-/tmp}
# betterlite-server's tests build alone: beside three light builds they ran the 16 GB runner out of memory 7 times from 11-28 13:38 (runs 46150624618, 46208233789)
solo=${turns}/betterlite-solo-rustc.lock
# the mutants check builds incrementally, and betterlite-core's tests were killed out of memory beside provider's lib build in two of three mutants baselines (runs 49260680827, 49302993005)
if [[ ${name}:${kind} = betterlite_core:test && -n ${incremental} ]]; then
  exec flock --exclusive "${solo}" "${@}"
fi
# the builds that peak over 4 GB at four jobs (11-23), so a 16 GB runner builds one of them at a time; each takes the shared lock first, the same order everywhere
case ${name}:${kind} in
  betterlite_server:test)
    # one token beside rustc's own caps it at two codegen workers: at 15.5 GB it still died on the 16 GB runner on 12-05 (run 47502786726), and two jobs instead of four saved up to 0.6 GB on 11-29
    jobs=${turns}/betterlite-server-jobs.fifo
    [[ -p ${jobs} ]] || mkfifo "${jobs}" || exit 1
    exec 9<> "${jobs}"
    printf '+' >&9
    CARGO_MAKEFLAGS="-j2 --jobserver-auth=fifo:${jobs}" exec flock --exclusive "${solo}" "${@}"
    ;;
  # edited shards died with exit 137 compiling betterlite-python beside the other builds in queue runs 50245033019 and 50253453978
  betterlite_server_management:test | betterlite_core:test | betterlite_logging:test | betterlite_db:test | betterlite_guardrails:test | betterlite_config:test | betterlite_openai:test | betterlite_oracle:test | betterlite_oracle:lib | betterlite_config:lib | betterlite_server:lib | betterlite_python:lib | betterlite_python:test)
    exec flock --shared "${solo}" flock "${turns}/betterlite-heavy-rustc.lock" "${@}"
    ;;
  *) ;;
esac
exec flock --shared "${solo}" "${@}"
