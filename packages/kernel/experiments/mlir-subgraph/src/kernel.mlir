// E467: lookup -> pool(mean) -> truncate -> l2, fused. One text a row of
// `out`; `out`'s width is the truncation, so only those columns of the
// table are read. Sums run in token order, then in column order, as the
// plain loop does. FM is replaced by "" or a fastmath attribute.
func.func @embed(%table: memref<?x?xf32>, %ids: memref<?x?xi32>, %mask: memref<?x?xi32>,
                 %out: memref<?x?xf32>) attributes {llvm.emit_c_interface} {
  %c0 = arith.constant 0 : index
  %c1 = arith.constant 1 : index
  %zero = arith.constant 0.0 : f32
  %one = arith.constant 1.0 : f32
  %tiny = arith.constant 1.17549435e-38 : f32
  %none = arith.constant 0 : i32
  %n = memref.dim %ids, %c0 : memref<?x?xi32>
  %len = memref.dim %ids, %c1 : memref<?x?xi32>
  %dims = memref.dim %out, %c1 : memref<?x?xf32>
  scf.for %i = %c0 to %n step %c1 {
    scf.for %k = %c0 to %dims step %c1 {
      memref.store %zero, %out[%i, %k] : memref<?x?xf32>
    }
    %count = scf.for %t = %c0 to %len step %c1 iter_args(%c = %zero) -> (f32) {
      %m = memref.load %mask[%i, %t] : memref<?x?xi32>
      %on = arith.cmpi ne, %m, %none : i32
      %next = scf.if %on -> (f32) {
        %id32 = memref.load %ids[%i, %t] : memref<?x?xi32>
        %id = arith.index_cast %id32 : i32 to index
        scf.for %k = %c0 to %dims step %c1 {
          %a = memref.load %out[%i, %k] : memref<?x?xf32>
          %w = memref.load %table[%id, %k] : memref<?x?xf32>
          %s = arith.addf %a, %w FM : f32
          memref.store %s, %out[%i, %k] : memref<?x?xf32>
        }
        %c2 = arith.addf %c, %one : f32
        scf.yield %c2 : f32
      } else {
        scf.yield %c : f32
      }
      scf.yield %next : f32
    }
    %div = arith.maximumf %count, %one : f32
    %ss = scf.for %k = %c0 to %dims step %c1 iter_args(%s = %zero) -> (f32) {
      %a = memref.load %out[%i, %k] : memref<?x?xf32>
      %v = arith.divf %a, %div FM : f32
      memref.store %v, %out[%i, %k] : memref<?x?xf32>
      %sq = arith.mulf %v, %v FM : f32
      %s2 = arith.addf %s, %sq FM : f32
      scf.yield %s2 : f32
    }
    %norm = math.sqrt %ss : f32
    %safe = arith.maximumf %norm, %tiny : f32
    scf.for %k = %c0 to %dims step %c1 {
      %v = memref.load %out[%i, %k] : memref<?x?xf32>
      %u = arith.divf %v, %safe FM : f32
      memref.store %u, %out[%i, %k] : memref<?x?xf32>
    }
  }
  return
}
